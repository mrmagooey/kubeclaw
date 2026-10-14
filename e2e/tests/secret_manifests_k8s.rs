// Renders the Kubernetes-secret-backend manifests with `kubectl kustomize` (no cluster needed,
// the same "unit" stand-in install_render.rs is) and pins the properties the spec's security
// model relies on: least-privilege Roles, an API token that exists ONLY when the Component is
// included, and additive egress.
mod support;

use support::kubectl_cmd;

fn repo_root() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .canonicalize()
        .expect("repo root")
}

fn kustomize(rel_path: &str) -> String {
    let out = kubectl_cmd()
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

/// The rendered document of `kind` whose top-level `metadata.name` is exactly `name`, with a
/// trailing newline so `"\n  - verb\n"` style assertions also match the last line.
fn doc(rendered: &str, kind: &str, name: &str) -> String {
    let kind_line = format!("\nkind: {kind}\n");
    let name_line = format!("\n  name: {name}\n");
    rendered
        .split("\n---\n")
        .map(|d| format!("\n{}\n", d.trim_start_matches("---\n")))
        .find(|d| d.contains(&kind_line) && d.contains(&name_line))
        .unwrap_or_else(|| panic!("no {kind} named {name} in the render"))
}

fn has_doc(rendered: &str, kind: &str, name: &str) -> bool {
    let kind_line = format!("\nkind: {kind}\n");
    let name_line = format!("\n  name: {name}\n");
    rendered
        .split("\n---\n")
        .map(|d| format!("\n{d}\n"))
        .any(|d| d.contains(&kind_line) && d.contains(&name_line))
}

#[test]
fn secret_namespaces_render_both_namespaces_with_least_privilege_roles() {
    let r = kustomize("deploy/secret-namespaces");
    assert!(has_doc(&r, "Namespace", "kubeclaw-secrets"));
    assert!(has_doc(&r, "Namespace", "kubeclaw-secrets-external"));

    let managed = doc(&r, "Role", "kubeclaw-broker-secrets");
    assert!(
        managed.contains("\n  namespace: kubeclaw-secrets\n"),
        "{managed}"
    );
    for verb in ["get", "create", "update", "delete"] {
        assert!(
            managed.contains(&format!("\n  - {verb}\n")),
            "managed Role lacks {verb}:\n{managed}"
        );
    }
    for forbidden in ["list", "watch", "patch", "deletecollection", "'*'", "\"*\""] {
        assert!(
            !managed.contains(forbidden),
            "managed Role must not grant {forbidden}:\n{managed}"
        );
    }

    let external = doc(&r, "Role", "kubeclaw-broker-secrets-external");
    assert!(
        external.contains("\n  namespace: kubeclaw-secrets-external\n"),
        "{external}"
    );
    assert!(external.contains("\n  - get\n"));
    for forbidden in [
        "create", "update", "delete", "list", "watch", "patch", "'*'", "\"*\"",
    ] {
        assert!(
            !external.contains(forbidden),
            "external Role is get-only, found {forbidden}:\n{external}"
        );
    }

    // Both Roles name only `secrets`.
    for d in [&managed, &external] {
        assert!(
            d.contains("\n  - secrets\n") && !d.contains("configmaps") && !d.contains("pods"),
            "{d}"
        );
    }
}

#[test]
fn the_e2e_secret_namespaces_overlay_binds_the_e2e_broker_service_account() {
    let r = kustomize("e2e/secret-namespaces");
    for name in [
        "kubeclaw-broker-secrets",
        "kubeclaw-broker-secrets-external",
    ] {
        let rb = doc(&r, "RoleBinding", name);
        assert!(rb.contains("\n  name: broker\n"), "{rb}");
        assert!(
            rb.contains("\n  namespace: kubeclaw-e2e\n"),
            "subject namespace patched:\n{rb}"
        );
    }
    // Positive control: the production-style standalone render still binds `kubeclaw`.
    let prod = kustomize("deploy/secret-namespaces");
    assert!(
        doc(&prod, "RoleBinding", "kubeclaw-broker-secrets").contains("\n  namespace: kubeclaw\n")
    );
}

#[test]
fn production_broker_has_no_api_token_without_the_component() {
    let r = kustomize("deploy/overlays/production");
    let broker = doc(&r, "Deployment", "broker");
    assert!(
        broker.contains("automountServiceAccountToken: false"),
        "{broker}"
    );
    assert!(!broker.contains("serviceAccountName"), "{broker}");
    assert!(!has_doc(&r, "ServiceAccount", "broker"));
    assert!(!has_doc(&r, "NetworkPolicy", "broker-egress-kube-api"));
}

#[test]
fn the_k8s_backend_component_gives_the_broker_its_own_token_and_additive_egress() {
    let r = kustomize("e2e/manifests");
    let broker = doc(&r, "Deployment", "broker");
    assert!(
        broker.contains("automountServiceAccountToken: true"),
        "{broker}"
    );
    assert!(broker.contains("serviceAccountName: broker"), "{broker}");
    assert!(has_doc(&r, "ServiceAccount", "broker"));
    let np = doc(&r, "NetworkPolicy", "broker-egress-kube-api");
    assert!(
        np.contains("cidr: 10.96.0.1/32") && np.contains("port: 443"),
        "{np}"
    );
    assert!(has_doc(
        &r,
        "CiliumNetworkPolicy",
        "broker-egress-apiserver"
    ));
    // The Component itself never selects the backend (that is the operator's explicit act).
    let component = std::fs::read_to_string(
        repo_root().join("deploy/components/secret-backend-kubernetes/kustomization.yaml"),
    )
    .expect("component kustomization");
    assert!(
        !component.contains("KUBECLAW_SECRET_BACKEND=")
            && !component.contains("name: KUBECLAW_SECRET_BACKEND"),
        "{component}"
    );
    // The existing broker-egress policy is untouched (still lists its fixture upstreams).
    let egress = doc(&r, "NetworkPolicy", "broker-egress");
    assert!(egress.contains("app: echo-upstream"), "{egress}");
}

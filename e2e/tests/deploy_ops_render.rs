// Render/consistency checks for deploy/ operational settings (#57 startupProbe,
// #84 base-namespace caveat). Reads files and runs `kubectl kustomize` only; no
// cluster needed.
use std::path::PathBuf;
use std::process::Command;

fn repo_root() -> PathBuf {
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
    String::from_utf8(out.stdout).expect("utf-8")
}

/// The rendered text of the `coordinator` Deployment document.
fn coordinator_deployment(rendered: &str) -> String {
    rendered
        .split("\n---\n")
        .find(|d| d.contains("kind: Deployment") && d.contains("\n  name: coordinator\n"))
        .expect("coordinator Deployment in render")
        .to_string()
}

/// Lines of the block `key:` (indented children only), as trimmed `k: v` text.
fn block(doc: &str, key: &str) -> Vec<String> {
    let lines: Vec<&str> = doc.lines().collect();
    let start = lines
        .iter()
        .position(|l| l.trim() == format!("{key}:"))
        .unwrap_or_else(|| panic!("no `{key}:` block"));
    let indent = lines[start].len() - lines[start].trim_start().len();
    lines[start + 1..]
        .iter()
        .take_while(|l| l.trim().is_empty() || l.len() - l.trim_start().len() > indent)
        .map(|l| l.trim().to_string())
        .collect()
}

fn int(b: &[String], k: &str) -> u32 {
    b.iter()
        .find_map(|l| l.strip_prefix(&format!("{k}: ")))
        .unwrap_or_else(|| panic!("no {k}"))
        .parse()
        .unwrap()
}

#[test]
fn coordinator_has_startup_probe_covering_five_minutes() {
    let dep = coordinator_deployment(&kustomize("deploy/overlays/production"));
    let sp = block(&dep, "startupProbe");
    assert!(sp.contains(&"path: /healthz".to_string()), "{sp:?}");
    assert!(sp.contains(&"port: 9001".to_string()), "{sp:?}");
    assert!(
        int(&sp, "failureThreshold") * int(&sp, "periodSeconds") >= 300,
        "{sp:?}"
    );
}

#[test]
fn liveness_and_readiness_are_unchanged() {
    let dep = coordinator_deployment(&kustomize("deploy/overlays/production"));
    let live = block(&dep, "livenessProbe");
    assert_eq!(int(&live, "initialDelaySeconds"), 10);
    assert_eq!(int(&live, "periodSeconds"), 10);
    let ready = block(&dep, "readinessProbe");
    assert_eq!(int(&ready, "initialDelaySeconds"), 3);
    assert_eq!(int(&ready, "periodSeconds"), 3);
}

#[test]
fn production_overlay_sets_namespace_env_to_kubeclaw() {
    let dep = coordinator_deployment(&kustomize("deploy/overlays/production"));
    let i = dep.find("name: KUBECLAW_NAMESPACE").expect("env present");
    let after: Vec<&str> = dep[i..].lines().take(2).collect();
    assert_eq!(after[1].trim(), "value: kubeclaw", "{after:?}");
}

#[test]
fn base_kustomization_says_it_is_not_installable_alone() {
    let k = std::fs::read_to_string(repo_root().join("deploy/base/kustomization.yaml")).unwrap();
    assert!(
        k.contains("not installable on its own") && k.contains("deploy/overlays/production"),
        "missing header comment"
    );
}

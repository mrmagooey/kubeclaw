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

// ---- #53 interactive-channel ingress and #87 network-policy probe references ----

fn reference(name: &str) -> String {
    std::fs::read_to_string(repo_root().join("deploy/reference").join(name))
        .unwrap_or_else(|e| panic!("deploy/reference/{name}: {e}"))
}

/// Non-comment lines, trimmed.
fn code_lines(doc: &str) -> Vec<String> {
    doc.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(String::from)
        .collect()
}

#[test]
fn interactive_channel_ingress_selects_t1_for_ingress_only() {
    let doc = reference("interactive-channel-ingress.yaml");
    let code = code_lines(&doc);
    assert!(
        code.contains(&"kind: NetworkPolicy".to_string()),
        "{code:?}"
    );
    let sel = block(&doc, "matchLabels");
    assert!(
        sel.contains(&"kubeclaw.io/workload: \"true\"".to_string()),
        "{sel:?}"
    );
    assert!(sel.contains(&"kubeclaw.io/tier: t1".to_string()), "{sel:?}");
    assert!(
        code.contains(&"policyTypes: [Ingress]".to_string()),
        "{code:?}"
    );
    // Additive and ingress-only: no egress rule of any kind, one source, one port.
    assert!(!code.iter().any(|l| l.starts_with("egress")), "{code:?}");
    assert_eq!(
        code.iter().filter(|l| l.starts_with("- from:")).count(),
        1,
        "{code:?}"
    );
    assert!(code.contains(&"port: ADAPTER_PORT".to_string()), "{code:?}");
    assert!(
        code.contains(&"kubernetes.io/metadata.name: INGRESS_CONTROLLER_NS".to_string()),
        "{code:?}"
    );
    assert!(
        doc.contains("ADDITIVE") && doc.contains("NO egress is widened"),
        "the header must state the additive / no-egress-widening contract"
    );
}

#[test]
fn netpol_probe_has_t1_job_and_unlabelled_control_with_pass_fail_output() {
    let doc = reference("netpol-probe.yaml");
    let docs: Vec<&str> = doc.split("\n---\n").collect();
    assert_eq!(docs.len(), 2, "one Job and one control Pod");
    let (job, control) = (docs[0], docs[1]);
    assert!(job.contains("kind: Job"), "{job}");
    assert!(job.contains("kubeclaw.io/workload: \"true\"") && job.contains("kubeclaw.io/tier: t1"));
    assert!(control.contains("kind: Pod"), "{control}");
    assert!(
        !control.contains("kubeclaw.io/workload") && !control.contains("kubeclaw.io/tier"),
        "the control must not carry workload labels"
    );
    assert!(control.contains("control-coordinator-9002"));
    for name in [
        "broker-8443",
        "restricted-dns",
        "coordinator-9000",
        "coordinator-9001",
        "coordinator-9002",
        "coordinator-9003",
        "broker-8444",
        "postgres-5432",
        "external-ip",
        "kube-dns",
        "internet",
    ] {
        assert!(job.contains(&format!(" {name} ")), "probe {name} missing");
    }
    for d in [job, control] {
        assert!(
            d.contains("echo \"PASS $1\"") && d.contains("echo \"FAIL $1\""),
            "{d}"
        );
        assert!(
            d.contains("[ \"$fails\" = 0 ]"),
            "must exit non-zero on a FAIL"
        );
        assert!(d.contains("curlimages/curl:8.10.1"));
    }
    assert!(
        std::fs::read_to_string(repo_root().join("docs/INSTALL.md"))
            .unwrap()
            .contains("curlimages/curl:8.10.1"),
        "the probe image must be the one INSTALL.md uses"
    );
}

#[test]
fn reference_policies_are_not_in_the_base_kustomization() {
    let k = std::fs::read_to_string(repo_root().join("deploy/base/kustomization.yaml")).unwrap();
    for f in ["interactive-channel-ingress", "netpol-probe", "reference/"] {
        assert!(!k.contains(f), "base must not include {f}");
    }
    for overlay in ["production"] {
        let rendered = kustomize(&format!("deploy/overlays/{overlay}"));
        assert!(!rendered.contains("kubeclaw-interactive-channel-ingress"));
        assert!(!rendered.contains("kubeclaw-netpol-probe"));
    }
}

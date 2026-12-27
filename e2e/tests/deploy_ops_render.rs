// Render/consistency checks for deploy/ operational settings (#57 startupProbe,
// #84 base-namespace caveat). Reads files and runs `kubectl kustomize` only; no
// cluster needed.
use std::path::PathBuf;
use std::process::Command;

mod support;

fn repo_root() -> PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .canonicalize()
        .expect("repo root")
}

fn kustomize(rel_path: &str) -> String {
    let out = support::kubectl_cmd()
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
    assert_eq!(int(&ready, "failureThreshold"), 3);
    // Readiness reads the database-backed state; startup and liveness stay on the static endpoint.
    assert!(ready.contains(&"path: /readyz".to_string()), "{ready:?}");
    assert!(live.contains(&"path: /healthz".to_string()), "{live:?}");
    let startup = block(&dep, "startupProbe");
    assert!(startup.contains(&"path: /healthz".to_string()), "{startup:?}");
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

const PROBES: [&str; 11] = [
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
];

/// (control pod document, T1 job document)
fn probe_docs() -> (String, String) {
    let doc = reference("netpol-probe.yaml");
    let docs: Vec<&str> = doc.split("\n---\n").collect();
    assert_eq!(docs.len(), 2, "one control Pod and one Job");
    assert!(docs[0].contains("kind: Pod") && docs[1].contains("kind: Job"));
    (docs[0].to_string(), docs[1].to_string())
}

/// The shell script of a probe document's `- |` command block, dedented.
fn script_of(doc: &str) -> String {
    let lines: Vec<&str> = doc.lines().collect();
    let start = lines
        .iter()
        .position(|l| l.trim() == "- |")
        .expect("script block")
        + 1;
    let indent = lines[start].len() - lines[start].trim_start().len();
    lines[start..]
        .iter()
        .take_while(|l| l.trim().is_empty() || l.len() - l.trim_start().len() >= indent)
        .map(|l| if l.len() >= indent { &l[indent..] } else { "" })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn netpol_probe_has_t1_job_and_labelled_control_with_pass_fail_output() {
    let (control, job) = probe_docs();
    assert!(job.contains("kubeclaw.io/workload: \"true\"") && job.contains("kubeclaw.io/tier: t1"));
    assert!(
        !code_lines(&control)
            .iter()
            .any(|l| l.starts_with("kubeclaw.io/workload") || l.starts_with("kubeclaw.io/tier")),
        "the control must not carry workload labels"
    );
    for c in [
        "control-coordinator-9002",
        "denied-unlabelled-postgres-5432",
        "control-kube-dns",
        "control-external-ip",
    ] {
        assert!(control.contains(c), "control {c} missing");
    }
    for name in PROBES {
        assert!(job.contains(&format!(" {name} ")), "probe {name} missing");
    }
    for d in [&control, &job] {
        assert!(
            d.contains("echo \"PASS $1\"") || d.contains("PASS control-external-ip"),
            "{d}"
        );
        assert!(
            d.contains("[ \"$fails\" = 0 ]"),
            "must exit non-zero on a FAIL"
        );
        assert!(d.contains("curlimages/curl:8.10.1"));
    }
    assert!(job.contains("SKIP $n"), "uncontrolled denials must SKIP");
    assert!(
        reference("netpol-probe.yaml").contains("DELIBERATE DEVIATION"),
        "the admin-client label must be documented"
    );
    assert!(
        std::fs::read_to_string(repo_root().join("docs/INSTALL.md"))
            .unwrap()
            .contains("curlimages/curl:8.10.1"),
        "the probe image must be the one INSTALL.md uses"
    );
}

/// Runs the Job's script offline with every network tool stubbed to FAIL (so every target looks unreachable) and the
/// given control log; returns (stdout, exit success).
fn run_job_script(control_log: &str) -> (String, bool) {
    let (_, job) = probe_docs();
    // Tests run on parallel threads of one process: the log length is not a unique name.
    static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "netpol-probe-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    for tool in ["nc", "nslookup", "curl"] {
        let p = bin.join(tool);
        std::fs::write(&p, "#!/bin/sh\nexit 1\n").unwrap();
        std::process::Command::new("chmod")
            .args(["+x", p.to_str().unwrap()])
            .status()
            .unwrap();
    }
    std::fs::write(dir.join("control.log"), control_log).unwrap();
    let out = Command::new("sh")
        .arg("-c")
        .arg(script_of(&job))
        .env(
            "PATH",
            format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
        )
        .env("NS", "ns")
        .env("CONTROL_LOG", dir.join("control.log"))
        .env("CONTROL_WAIT", "0")
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    (
        String::from_utf8_lossy(&out.stdout).to_string(),
        out.status.success(),
    )
}

#[test]
fn probe_denials_pass_only_with_a_passing_control() {
    let all_pass =
        "KUBE_DNS_IP=10.0.0.1\nPASS control-coordinator-9002\nPASS control-kube-dns\nPASS control-external-ip\nSUMMARY failures=0\n";
    let (out, _) = run_job_script(all_pass);
    for n in [
        "coordinator-9002",
        "postgres-5432",
        "external-ip",
        "internet",
        "kube-dns",
        "coordinator-9003",
        "broker-8444",
    ] {
        assert!(out.contains(&format!("PASS {n}\n")), "{n}: {out}");
    }
    // The stubs make every ALLOWED probe fail, which must fail the Job.
    assert!(out.contains("FAIL broker-8443"), "{out}");
    assert!(!run_job_script(all_pass).1, "a FAIL must exit non-zero");

    // Control failed / absent for everything: the controlled denials must SKIP, never PASS.
    let (out, _) = run_job_script("SUMMARY failures=4\nFAIL control-coordinator-9002\n");
    for n in [
        "coordinator-9002",
        "postgres-5432",
        "external-ip",
        "internet",
        "kube-dns",
    ] {
        assert!(out.contains(&format!("SKIP {n} (")), "{n}: {out}");
        assert!(!out.contains(&format!("PASS {n}\n")), "{n}: {out}");
    }
    // A no-internet control SKIP (not PASS) skips only the external denials.
    let (out, _) = run_job_script(
        "PASS control-coordinator-9002\nSKIP control-external-ip (no internet)\nSUMMARY failures=0\n",
    );
    assert!(out.contains("SKIP external-ip ("), "{out}");
    assert!(out.contains("PASS coordinator-9002\n"), "{out}");
}

#[test]
fn reference_policies_are_not_in_the_base_kustomization() {
    let k = std::fs::read_to_string(repo_root().join("deploy/base/kustomization.yaml")).unwrap();
    for f in ["interactive-channel-ingress", "netpol-probe", "reference/"] {
        assert!(!k.contains(f), "base must not include {f}");
    }
    let rendered = kustomize("deploy/overlays/production");
    assert!(!rendered.contains("kubeclaw-interactive-channel-ingress"));
    assert!(!rendered.contains("kubeclaw-netpol-probe"));
}

// ---- single-namespace component (deploy/components/single-namespace) ----

/// Rendered documents of `rel_path`.
fn docs(rel_path: &str) -> Vec<String> {
    kustomize(rel_path)
        .split("\n---\n")
        .map(String::from)
        .collect()
}

fn named<'a>(docs: &'a [String], kind: &str, name: &str) -> Option<&'a String> {
    docs.iter()
        .find(|d| d.contains(&format!("\nkind: {kind}\n")) && d.contains(&format!("\n  name: {name}\n")))
}

#[test]
fn single_namespace_overlay_has_no_cluster_scoped_rbac() {
    let d = docs("deploy/overlays/single-namespace");
    for d in &d {
        assert!(
            !d.contains("\nkind: ClusterRole\n") && !d.contains("\nkind: ClusterRoleBinding\n"),
            "cluster-scoped RBAC left in the render:\n{d}"
        );
    }
    // Every Role and RoleBinding stays in the namespace.
    for d in d.iter().filter(|d| d.contains("\nkind: Role\n") || d.contains("\nkind: RoleBinding\n")) {
        assert!(d.contains("\n  namespace: kubeclaw\n"), "{d}");
    }
    // The production overlay still has them (the component is what removes them).
    let prod = docs("deploy/overlays/production");
    assert_eq!(prod.iter().filter(|d| d.contains("\nkind: ClusterRoleBinding\n")).count(), 3);
}

#[test]
fn single_namespace_dns_forwards_only_the_namespace_zone_and_has_no_token() {
    let d = docs("deploy/overlays/single-namespace");
    for cm in ["restricted-dns-corefile", "broker-dns-corefile"] {
        let doc = named(&d, "ConfigMap", cm).unwrap_or_else(|| panic!("{cm}"));
        assert!(doc.contains("kubeclaw.svc.cluster.local:53 {"), "{doc}");
        assert!(!doc.contains("kubernetes cluster.local"), "the kubernetes plugin must be gone: {doc}");
    }
    let broker_dns = named(&d, "ConfigMap", "broker-dns-corefile").unwrap();
    for zone in ["cluster.local:53 {", "in-addr.arpa:53 {", "ip6.arpa:53 {"] {
        assert!(broker_dns.contains(zone), "broker-dns must refuse {zone}");
    }
    let restricted = named(&d, "ConfigMap", "restricted-dns-corefile").unwrap();
    // restricted-dns answers nothing outside the namespace zone: its root block forwards nowhere.
    let root = &restricted[restricted.find(".:53 {").expect("root block")..];
    let root = &root[..root.find('}').expect("root block end")];
    assert!(!root.contains("forward"), "restricted-dns must not forward the root zone: {root}");
    for dep in ["restricted-dns", "broker-dns"] {
        let doc = named(&d, "Deployment", dep).unwrap();
        assert!(doc.contains("automountServiceAccountToken: false"), "{doc}");
        let sa = named(&d, "ServiceAccount", dep).unwrap();
        assert!(sa.contains("automountServiceAccountToken: false"), "{sa}");
        let np = named(&d, "NetworkPolicy", &format!("{dep}-egress")).unwrap();
        assert!(np.contains("k8s-app: kube-dns") && !np.contains("ipBlock"), "{np}");
        assert!(named(&d, "CiliumNetworkPolicy", &format!("{dep}-egress-apiserver")).is_none());
    }
    assert!(named(&d, "Deployment", "broker-dns").unwrap().contains("dnsPolicy: ClusterFirst"));
    // The coordinator keeps its API-server access (its own Jobs) and loses only the capability-namespace peer.
    let coord = named(&d, "NetworkPolicy", "coordinator-egress").unwrap();
    assert!(!coord.contains("kubeclaw.io/capability-namespace"), "{coord}");
    assert!(coord.contains("kubeclaw.io/role: capability"), "{coord}");
    assert!(named(&d, "CiliumNetworkPolicy", "coordinator-egress-apiserver").is_some());
}

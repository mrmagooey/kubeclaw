// Renders the base manifests with `kubectl kustomize` (no cluster) and pins P7's network half:
// the broker exposes 8444, only the coordinator may reach it, 8443 stays reachable exactly as
// before, and no workload policy opens 8444.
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

fn docs(rendered: &str) -> Vec<String> {
    rendered
        .split("\n---\n")
        .map(|d| format!("\n{}\n", d.trim_start_matches("---\n")))
        .collect()
}

fn doc(rendered: &str, kind: &str, name: &str) -> String {
    let kind_line = format!("\nkind: {kind}\n");
    let name_line = format!("\n  name: {name}\n");
    docs(rendered)
        .into_iter()
        .find(|d| d.contains(&kind_line) && d.contains(&name_line))
        .unwrap_or_else(|| panic!("no {kind} named {name} in the render"))
}

/// The `spec.ingress` rules of a NetworkPolicy doc, one string per rule.
fn ingress_rules(policy: &str) -> Vec<String> {
    let start = policy
        .find("\n  ingress:\n")
        .expect("policy has an ingress section")
        + "\n  ingress:\n".len();
    let end = policy[start..]
        .find("\n  podSelector:")
        .expect("ingress is followed by podSelector (kustomize sorts keys)");
    let block = format!("\n{}", &policy[start..start + end]);
    block.split("\n  - ").skip(1).map(str::to_string).collect()
}

const OVERLAYS: [&str; 2] = ["deploy/overlays/production", "e2e/manifests"];

#[test]
fn the_broker_exposes_8444_next_to_8443() {
    for overlay in OVERLAYS {
        let r = kustomize(overlay);
        let svc = doc(&r, "Service", "broker");
        assert!(
            svc.contains("port: 8443") && svc.contains("targetPort: 8443"),
            "{overlay}:\n{svc}"
        );
        assert!(
            svc.contains("name: internal")
                && svc.contains("port: 8444")
                && svc.contains("targetPort: 8444"),
            "{overlay}:\n{svc}"
        );
        let dep = doc(&r, "Deployment", "broker");
        assert!(
            dep.contains("containerPort: 8443") && dep.contains("containerPort: 8444"),
            "{overlay}:\n{dep}"
        );
        // The readiness/liveness probes still target 8443 only: a down internal listener must
        // not be what takes the broker out of rotation for every workload.
        assert!(!dep.contains("port: 8444\n"), "no probe on 8444: {overlay}");
    }
}

#[test]
fn broker_ingress_leaves_8443_open_and_restricts_8444_to_the_coordinator() {
    for overlay in OVERLAYS {
        let r = kustomize(overlay);
        let policy = doc(&r, "NetworkPolicy", "broker-ingress");
        assert!(
            policy.contains("\n  - Ingress\n") && !policy.contains("\n  - Egress\n"),
            "{policy}"
        );
        assert!(policy.contains("app: broker"), "{policy}");
        let rules = ingress_rules(&policy);
        assert_eq!(rules.len(), 2, "{overlay}: exactly two rules:\n{policy}");
        // Rule 1: 8443, any source (no `from`), nothing else.
        assert!(
            rules[0].contains("port: 8443")
                && !rules[0].contains("from:")
                && !rules[0].contains("8444"),
            "{}",
            rules[0]
        );
        // Rule 2: 8444, from the coordinator pods only, nothing else.
        assert!(
            rules[1].contains("from:")
                && rules[1].contains("app: coordinator")
                && rules[1].contains("port: 8444")
                && !rules[1].contains("8443")
                && !rules[1].contains("namespaceSelector")
                && !rules[1].contains("ipBlock"),
            "{}",
            rules[1]
        );
    }
}

#[test]
fn p7_the_coordinator_may_dial_8444_and_no_other_policy_names_it() {
    for overlay in OVERLAYS {
        let r = kustomize(overlay);
        let egress = doc(&r, "NetworkPolicy", "coordinator-egress");
        assert_eq!(
            egress.matches("port: 8444").count(),
            1,
            "{overlay}:\n{egress}"
        );
        // The 8444 line sits in the same rule as the broker podSelector (kustomize sorts keys,
        // so `ports` precedes `to` inside the rule: look at the whole rule).
        let at = egress.find("port: 8444").unwrap();
        let rule_start = egress[..at].rfind("\n  - ").expect("start of the rule");
        let rule_end = egress[at..]
            .find("\n  - ")
            .map(|i| at + i)
            .unwrap_or(egress.len());
        let rule = &egress[rule_start..rule_end];
        assert!(
            rule.contains("app: broker") && rule.contains("port: 8443"),
            "{overlay}:\n{rule}"
        );

        // Every NetworkPolicy that mentions 8444 at all is exactly one of those two.
        let mut mentioning: Vec<String> = docs(&r)
            .into_iter()
            .filter(|d| d.contains("\nkind: NetworkPolicy\n") && d.contains("8444"))
            .map(|d| {
                d.lines()
                    .find(|l| l.starts_with("  name: "))
                    .unwrap()
                    .trim_start_matches("  name: ")
                    .to_string()
            })
            .collect();
        mentioning.sort();
        assert_eq!(
            mentioning,
            vec!["broker-ingress", "coordinator-egress"],
            "{overlay}"
        );

        // Spell out the workload side: a tool pod's egress reaches the broker on 8443 only.
        for name in ["kubeclaw-workload-egress", "kubeclaw-workload-t1-egress"] {
            let p = doc(&r, "NetworkPolicy", name);
            assert!(
                !p.contains("8444"),
                "{name} must not open the internal port:\n{p}"
            );
        }
        let workload = doc(&r, "NetworkPolicy", "kubeclaw-workload-egress");
        assert!(
            workload.contains("port: 8443"),
            "positive control:\n{workload}"
        );
    }
}

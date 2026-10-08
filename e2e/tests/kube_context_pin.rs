//! Harness guard (docs/specs/2026-10-07-v2-workload-identity.md §18): every `kubectl` the e2e support code spawns is
//! pinned to the `kubeclaw-v2` context, so a shared current-context change (another agent running `kubectl config
//! use-context`, a second minikube profile) cannot redirect the tests. No cluster is contacted here.
use std::path::{Path, PathBuf};

mod support;

fn e2e_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Every `.rs` file under `e2e/tests` and `e2e/src`, except this guard (it spells the needles it searches for).
fn sources() -> Vec<PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_dir() {
                walk(&p, out);
            } else if p.extension().is_some_and(|e| e == "rs")
                && p.file_name().is_some_and(|n| n != "kube_context_pin.rs")
            {
                out.push(p);
            }
        }
    }
    let mut out = Vec::new();
    walk(&e2e_root().join("tests"), &mut out);
    walk(&e2e_root().join("src"), &mut out);
    out
}

fn bare_kubectl_needle() -> String {
    format!("Command::new(\"{}\")", "kubectl")
}

#[test]
fn no_e2e_source_builds_a_bare_kubectl_command_outside_kubectl_cmd() {
    let needle = bare_kubectl_needle();
    let mut sites = Vec::new();
    for path in sources() {
        let text = std::fs::read_to_string(&path).unwrap();
        for (i, line) in text.lines().enumerate() {
            if line.contains(&needle) {
                sites.push(format!("{}:{}", path.display(), i + 1));
            }
        }
    }
    // Exactly ONE is allowed: the body of `kubectl_cmd` in support/mod.rs.
    assert!(
        sites.len() == 1 && sites[0].contains("support/mod.rs"),
        "{} bare kubectl command site(s), want exactly the one inside support::kubectl_cmd: {sites:#?}",
        sites.len()
    );
}

#[test]
fn every_minikube_invocation_names_the_kubeclaw_v2_profile() {
    let mut seen = 0;
    for path in sources() {
        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        for (i, line) in lines.iter().enumerate() {
            if line.contains("\"minikube\"") {
                seen += 1;
                let window = lines[i..lines.len().min(i + 4)].join("\n");
                assert!(
                    window.contains("\"-p\"") && window.contains("\"kubeclaw-v2\""),
                    "{}:{}: minikube without -p kubeclaw-v2:\n{window}",
                    path.display(),
                    i + 1
                );
            }
        }
    }
    assert!(
        seen >= 2,
        "positive control: the scan must see the two existing minikube call sites, saw {seen}"
    );
}

#[test]
fn kubectl_cmd_carries_the_context_flag_first() {
    let cmd = support::kubectl_cmd();
    assert_eq!(cmd.get_program().to_string_lossy(), "kubectl");
    let args: Vec<String> = cmd
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert_eq!(&args[..2], ["--context", "kubeclaw-v2"], "{args:?}");
    // Positive control: arguments added by a caller land AFTER the pin.
    let mut cmd = support::kubectl_cmd();
    cmd.args(["get", "pods"]);
    let args: Vec<String> = cmd
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert_eq!(args, ["--context", "kubeclaw-v2", "get", "pods"]);
}

#[test]
fn the_pinned_context_equals_the_cluster_up_profile_and_the_scripts_pin_it() {
    let up = std::fs::read_to_string(e2e_root().join("cluster-up.sh")).unwrap();
    let profile = up
        .lines()
        .find_map(|l| l.strip_prefix("PROFILE="))
        .expect("cluster-up.sh defines PROFILE")
        .trim_matches('"');
    assert_eq!(
        profile,
        support::KUBE_CONTEXT,
        "minikube names the kubectl context after the profile"
    );
    for script in ["cluster-up.sh", "cluster-down.sh"] {
        let text = std::fs::read_to_string(e2e_root().join(script)).unwrap();
        assert!(
            text.contains("command kubectl --context \"${PROFILE}\" \"$@\""),
            "{script} must define the pinning kubectl() function"
        );
        assert!(
            !text.contains("\"kubectl port-forward"),
            "{script}: the pkill pattern must not assume `kubectl port-forward` is adjacent"
        );
    }
}

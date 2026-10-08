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

/// The `"kubectl"` string literal (quote, kubectl, quote), spelled so this guard does not contain it itself.
fn kubectl_literal() -> String {
    format!("\"{}\"", "kubectl")
}

/// Whitespace-normalised view of a source file: every run of whitespace becomes one space, so a literal split across
/// lines (`Command::new(\n    "kubectl",\n)`) or wrapped (`Command::new("timeout").args(["5", "kubectl"])`) reads the
/// same as the one-liner. Any `"kubectl"` literal is a way to spawn kubectl; prose that merely mentions kubectl inside
/// a longer string does not match.
fn kubectl_literals(text: &str) -> usize {
    let normalised = text.split_whitespace().collect::<Vec<_>>().join(" ");
    normalised.matches(&kubectl_literal()).count()
}

#[test]
fn the_literal_scan_sees_multi_line_wrapped_and_one_line_sites() {
    let one = format!("Command::new({})", kubectl_literal());
    let multi = format!("Command::new(\n        {},\n    )", kubectl_literal());
    let wrapped = format!(
        "Command::new(\"timeout\").args([\"5\", {}, \"get\"])",
        kubectl_literal()
    );
    for site in [&one, &multi, &wrapped] {
        assert_eq!(kubectl_literals(site), 1, "{site}");
    }
    // Negative controls: prose and the pinned helper's name are not sites.
    assert_eq!(
        kubectl_literals("\"kubectl apply failed\" kubectl_cmd()"),
        0
    );
}

#[test]
fn no_e2e_source_spells_a_kubectl_literal_outside_kubectl_cmd() {
    let mut sites = Vec::new();
    for path in sources() {
        let n = kubectl_literals(&std::fs::read_to_string(&path).unwrap());
        if n > 0 {
            sites.push((path.display().to_string(), n));
        }
    }
    // Exactly ONE is allowed: the body of `kubectl_cmd` in support/mod.rs.
    assert!(
        sites.len() == 1 && sites[0].0.ends_with("support/mod.rs") && sites[0].1 == 1,
        "want exactly the one literal inside support::kubectl_cmd, found: {sites:#?}"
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

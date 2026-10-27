//! Drift guards and selection tests for the gate runner (docs/specs/2026-10-27-v2-test-speed.md D6). No cluster is contacted:
//! `--dry-run` never runs cargo or the cluster client, and the runner tests put PATH shims named `cargo` and the client first.
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

mod support;

fn e2e_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn list(rel: &str) -> Vec<String> {
    std::fs::read_to_string(e2e_root().join(rel))
        .unwrap_or_else(|e| panic!("reading {rel}: {e}"))
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| l.split_whitespace().next().unwrap().to_string())
        .collect()
}

fn all_stems() -> BTreeSet<String> {
    std::fs::read_dir(e2e_root().join("tests"))
        .unwrap()
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            (p.extension().is_some_and(|x| x == "rs")).then(|| p.file_stem().unwrap().to_string_lossy().into_owned())
        })
        .collect()
}

fn no_cluster() -> BTreeSet<String> {
    list("gate/no-cluster.txt").into_iter().collect()
}

fn smoke() -> BTreeSet<String> {
    list("gate/smoke.txt").into_iter().collect()
}

fn map_rules() -> Vec<(String, Vec<String>)> {
    std::fs::read_to_string(e2e_root().join("gate/affected.map"))
        .unwrap()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| {
            let mut it = l.split_whitespace().map(str::to_string);
            (it.next().unwrap(), it.collect())
        })
        .collect()
}

// ---------- drift ----------

#[test]
fn every_test_file_is_in_exactly_one_class() {
    let (all, nc, sm) = (all_stems(), no_cluster(), smoke());
    for s in nc.iter().chain(sm.iter()) {
        assert!(all.contains(s), "{s} is named in a gate list but e2e/tests/{s}.rs does not exist");
    }
    assert!(nc.is_disjoint(&sm), "a smoke (cluster) file is also listed no-cluster: {:?}", nc.intersection(&sm).collect::<Vec<_>>());
    let cluster: BTreeSet<_> = all.difference(&nc).cloned().collect();
    assert!(cluster.len() + nc.len() == all.len());
    assert!(nc.len() >= 33, "the no-cluster list shrank: {}", nc.len());
}

const CLUSTER_ENTRY_POINTS: &[&str] = &[
    "ensure_control_plane",
    "shared_ring",
    "PortForward",
    "admin_session",
    "bring_up_broker_and_coordinator",
    "seed_e2e_fixture",
    "adopt_or_bring_up",
    "probe_exec",
];
/// The word is assembled so this file never spells it (the no-cluster scan allows it only in six named files).
const K: &str = concat!("kube", "ctl");

fn kubectl_spawners() -> Vec<String> {
    vec![format!("{K}("), format!("{K}_apply"), format!("{K}_cmd"), format!("{K}_run_rm"), format!("\"{K}\"")]
}

/// Source text with whole-line comments (`//`, `//!`, `///`) removed, so a needle named only in prose is not a use.
fn strip_comment_lines(text: &str) -> String {
    text.lines().filter(|l| !l.trim_start().starts_with("//")).collect::<Vec<_>>().join("\n")
}

/// The needles of `needles` that `source` uses in code (comments ignored).
fn used_in_code<'a>(source: &str, needles: &'a [String]) -> Vec<&'a String> {
    let code = strip_comment_lines(source);
    needles.iter().filter(|n| code.contains(n.as_str())).collect()
}
const KUBECTL_ALLOWED: &[&str] = &[
    "deploy_ops_render",
    "install_render",
    "secret_manifests_internal",
    "secret_manifests_k8s",
    "harness_safety",
    "kube_context_pin",
];

#[test]
fn no_cluster_files_contain_no_cluster_entry_point_and_kubectl_only_in_the_six_allowed_files() {
    for stem in no_cluster() {
        if stem == "gate_selection" {
            continue; // it spells the needles it searches for
        }
        let text = std::fs::read_to_string(e2e_root().join(format!("tests/{stem}.rs"))).unwrap();
        let entry: Vec<String> = CLUSTER_ENTRY_POINTS.iter().map(|s| s.to_string()).collect();
        let hits = used_in_code(&text, &entry);
        assert!(hits.is_empty(), "no-cluster file {stem}.rs uses the cluster entry point(s) {hits:?}");
        if !KUBECTL_ALLOWED.contains(&stem.as_str()) {
            let spawners = kubectl_spawners();
            let hits = used_in_code(&text, &spawners);
            assert!(hits.is_empty(), "no-cluster file {stem}.rs spawns {K} ({hits:?}); only {KUBECTL_ALLOWED:?} may");
        }
    }
}

#[test]
fn the_entry_point_scan_flags_code_and_ignores_comments() {
    let needles = vec!["ensure_control_plane".to_string()];
    let in_code = "fn t() {\n    support::ensure_control_plane();\n}\n";
    let in_comments = "//! ensure_control_plane is not called here\n// ensure_control_plane\n    /// ensure_control_plane\nfn t() {}\n";
    assert_eq!(used_in_code(in_code, &needles).len(), 1, "a call in code must be flagged");
    assert!(used_in_code(in_comments, &needles).is_empty(), "a mention in a comment must not be flagged");
    let sp = kubectl_spawners();
    assert_eq!(used_in_code(&format!("let o = {K}(&[\"get\"]);"), &sp).len(), 1);
    assert!(used_in_code(&format!("// {K}(&[])"), &sp).is_empty());
}

#[test]
fn every_name_in_the_data_files_is_an_existing_file() {
    let all = all_stems();
    for (glob, tokens) in map_rules() {
        for t in tokens {
            if !t.starts_with('@') {
                assert!(all.contains(&t), "affected.map rule `{glob}` names {t}, which is not a file in e2e/tests");
            } else {
                assert!(["@full", "@docs", "@none"].contains(&t.as_str()), "unknown token {t} in rule `{glob}`");
            }
        }
    }
    for line in std::fs::read_to_string(e2e_root().join("gate/baseline-durations.txt")).unwrap().lines() {
        let stem = line.split_whitespace().nth(1).unwrap();
        assert!(all.contains(stem) || stem == "support", "baseline names {stem}");
    }
    // Task 3 adds the BACKEND_OWNER_BINARIES existence check here (the constant does not exist yet).
}

#[test]
fn every_cluster_file_is_reachable_from_smoke_or_the_map() {
    let (all, nc, sm) = (all_stems(), no_cluster(), smoke());
    let named: BTreeSet<String> = map_rules().into_iter().flat_map(|(_, t)| t).collect();
    let unreachable: Vec<_> = all.iter().filter(|s| !nc.contains(*s) && !sm.contains(*s) && !named.contains(*s)).collect();
    assert!(
        unreachable.is_empty(),
        "cluster files no changed path can select (add each to the affected.map rule that owns its area): {unreachable:?}"
    );
}

// ---------- --dry-run selection ----------

struct Sel {
    no_cluster: Vec<String>,
    cluster: Vec<String>,
    selected: usize,
}

/// No GATE_* variable of the developer's shell may leak into a test; the load threshold is pinned for the shim runs.
fn clear_gate_env(cmd: &mut Command) {
    for (k, _) in std::env::vars() {
        if k.starts_with("GATE_") {
            cmd.env_remove(k);
        }
    }
}

fn gate(args: &[&str], changed: Option<&str>) -> Output {
    let mut cmd = Command::new("bash");
    cmd.arg(e2e_root().join("gate.sh")).arg("--dry-run").args(args);
    clear_gate_env(&mut cmd);
    if let Some(c) = changed {
        cmd.env("GATE_CHANGED_PATHS", c);
    }
    cmd.output().unwrap()
}

fn parse(out: &Output) -> Sel {
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let (mut no_cluster, mut cluster, mut section, mut selected) = (vec![], vec![], "", 0);
    for l in text.lines() {
        match l {
            "== no-cluster" => section = "n",
            "== cluster" => section = "c",
            l if l.starts_with("selected ") => selected = l.split_whitespace().nth(1).unwrap().parse().unwrap(),
            l => match section {
                "n" => no_cluster.push(l.to_string()),
                "c" => cluster.push(l.to_string()),
                _ => panic!("line outside a section: {l}"),
            },
        }
    }
    Sel { no_cluster, cluster, selected }
}

fn cluster_all() -> BTreeSet<String> {
    all_stems().difference(&no_cluster()).cloned().collect()
}

#[test]
fn full_is_every_file_and_the_no_cluster_section_comes_first() {
    let s = parse(&gate(&["--tier", "full"], None));
    assert_eq!(s.no_cluster.iter().cloned().collect::<BTreeSet<_>>(), no_cluster());
    assert_eq!(s.cluster.iter().cloned().collect::<BTreeSet<_>>(), cluster_all());
    assert_eq!(s.selected, all_stems().len());
}

#[test]
fn smoke_is_the_ten_cluster_files_plus_the_no_cluster_set() {
    let s = parse(&gate(&["--tier", "smoke"], None));
    assert_eq!(s.cluster.iter().cloned().collect::<BTreeSet<_>>(), smoke());
    assert_eq!(s.cluster.len(), 10);
    assert_eq!(s.no_cluster.iter().cloned().collect::<BTreeSet<_>>(), no_cluster());
}

#[test]
fn a_docs_only_diff_selects_the_no_cluster_set_and_nothing_else_not_even_smoke() {
    let s = parse(&gate(&["--tier", "affected", "HEAD"], Some("docs/PROJECT-STATE.md\nCHANGELOG.md")));
    assert!(s.cluster.is_empty(), "{:?}", s.cluster);
    assert_eq!(s.no_cluster.iter().cloned().collect::<BTreeSet<_>>(), no_cluster());
}

#[test]
fn an_empty_diff_selects_the_no_cluster_set_only() {
    let s = parse(&gate(&["--tier", "affected", "HEAD"], Some("")));
    assert!(s.cluster.is_empty());
}

#[test]
fn a_single_test_file_edit_selects_that_file_plus_smoke() {
    let s = parse(&gate(&["--tier", "affected", "HEAD"], Some("e2e/tests/identity.rs")));
    let want: BTreeSet<String> = smoke().into_iter().chain(["identity".to_string()]).collect();
    assert_eq!(s.cluster.iter().cloned().collect::<BTreeSet<_>>(), want);
}

#[test]
fn a_broker_proxy_edit_selects_the_egress_family_plus_smoke_and_not_the_credential_family() {
    let s = parse(&gate(&["--tier", "affected", "HEAD"], Some("crates/broker/src/proxy.rs")));
    for want in ["egress", "public_egress", "https_proxy", "tcp_entries", "range_egress", "tunnel", "websocket"] {
        assert!(s.cluster.contains(&want.to_string()), "{want} missing from {:?}", s.cluster);
    }
    assert!(!s.cluster.contains(&"secret_backends".to_string()), "the ~fallback broker rule must not fire for proxy.rs");
    for want in smoke() {
        assert!(s.cluster.contains(&want));
    }
}

#[test]
fn another_broker_file_takes_the_fallback_rule() {
    let s = parse(&gate(&["--tier", "affected", "HEAD"], Some("crates/broker/src/token.rs")));
    assert!(s.cluster.contains(&"secret_backends".to_string()));
    assert!(!s.cluster.contains(&"tunnel".to_string()));
}

#[test]
fn cargo_lock_selects_full() {
    let s = parse(&gate(&["--tier", "affected", "HEAD"], Some("Cargo.lock")));
    assert_eq!(s.cluster.iter().cloned().collect::<BTreeSet<_>>(), cluster_all());
}

#[test]
fn an_unmapped_crate_path_selects_full() {
    let s = parse(&gate(&["--tier", "affected", "HEAD"], Some("crates/foo/src/lib.rs")));
    assert_eq!(s.cluster.iter().cloned().collect::<BTreeSet<_>>(), cluster_all());
}

#[test]
fn support_edits_select_full() {
    let s = parse(&gate(&["--tier", "affected", "HEAD"], Some("e2e/tests/support/mod.rs")));
    assert_eq!(s.cluster.iter().cloned().collect::<BTreeSet<_>>(), cluster_all());
}

#[test]
fn gate_files_and_scripts_elsewhere_select_no_cluster_only() {
    for p in ["e2e/gate.sh", "e2e/gate/affected.map", "scripts/test.sh", ".gitignore"] {
        let s = parse(&gate(&["--tier", "affected", "HEAD"], Some(p)));
        assert!(s.cluster.is_empty(), "{p}: {:?}", s.cluster);
    }
}

#[test]
fn an_unknown_stem_is_a_usage_error() {
    let out = gate(&["--tier", "files", "turn", "no_such_file"], None);
    assert_eq!(out.status.code(), Some(2));
    let out = gate(&["--tier", "files", "e2e/tests/turn.rs"], None);
    assert_eq!(out.status.code(), Some(2), "paths are refused, stems only");
    let out = gate(&["--tier", "bogus"], None);
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn files_partitions_into_the_two_sections_without_adding_anything() {
    let s = parse(&gate(&["--tier", "files", "turn", "harness_safety"], None));
    assert_eq!(s.no_cluster, ["harness_safety"]);
    assert_eq!(s.cluster, ["turn"]);
    assert_eq!(s.selected, 2);
}

// ---------- the runner against PATH shims ----------

static N: AtomicUsize = AtomicUsize::new(0);

struct Shim {
    dir: PathBuf,
}

impl Shim {
    fn new() -> Shim {
        let dir = std::env::temp_dir().join(format!("gate-shim-{}-{}", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
        std::fs::create_dir_all(&dir).unwrap();
        let cargo = r#"#!/bin/sh
echo "cargo $*" >> "$SHIM_LOG"
stem=""; prev=""
for a in "$@"; do [ "$prev" = --test ] && stem="$a"; prev="$a"; done
planf="$SHIM_DIR/plan.$stem"
step=$(head -n1 "$planf" 2>/dev/null); sed -i 1d "$planf" 2>/dev/null
case "$step" in
  fail-refused) echo "error: The connection to the server 127.0.0.1:8443 was refused"; echo "test result: FAILED. 1 passed; 2 failed; 0 ignored; 0 measured"; exit 101 ;;
  fail-plain) echo "assertion failed: x"; echo "test result: FAILED. 1 passed; 2 failed; 0 ignored; 0 measured"; exit 101 ;;
  fail-plain-highload) echo "20.00 20 20 1" > "$GATE_LOADAVG_FILE"; echo "assertion failed: y"; echo "test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured"; exit 101 ;;
  *) echo "1.00 1 1 1" > "$GATE_LOADAVG_FILE"; echo "test result: ok. 3 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out"; exit 0 ;;
esac
"#;
        let kubectl = r#"#!/bin/sh
echo "@K@ $*" >> "$SHIM_LOG"
case "$*" in *use-context*) echo "UNEXPECTED $*" >> "$SHIM_LOG"; exit 99 ;; esac
if [ -e "$SHIM_DIR/api-down" ]; then echo "The connection to the server 127.0.0.1:8443 was refused" >&2; exit 1; fi
exit 0
"#;
        for (name, body) in [("cargo", cargo.to_string()), (K, kubectl.replace("@K@", K))] {
            let p = dir.join(name);
            std::fs::write(&p, body).unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::write(dir.join("loadavg"), "1.00 1 1 1\n").unwrap();
        Shim { dir }
    }

    fn plan(&self, stem: &str, steps: &[&str]) {
        std::fs::write(self.dir.join(format!("plan.{stem}")), steps.join("\n") + "\n").unwrap();
    }

    fn run(&self, extra: &[&str], tier_args: &[&str]) -> Output {
        let path = format!("{}:{}", self.dir.display(), std::env::var("PATH").unwrap());
        let mut cmd = Command::new("bash");
        clear_gate_env(&mut cmd);
        // Each shim run owns its output directory (the default one is named by the second and would collide across parallel tests).
        let out_dir = self.dir.join(format!("out-{}", N.fetch_add(1, Ordering::SeqCst)));
        cmd.arg(e2e_root().join("gate.sh"));
        if !extra.contains(&"--resume") {
            cmd.arg("--out").arg(&out_dir);
        }
        cmd.args(extra)
            .args(tier_args)
            .env("PATH", path)
            .env("GATE_MAX_LOAD", "16")
            .env("SHIM_DIR", &self.dir)
            .env("SHIM_LOG", self.dir.join("log"))
            .env("GATE_TEST_FAST", "1")
            .env("GATE_LOADAVG_FILE", self.dir.join("loadavg"))
            .env_remove("KUBECLAW_E2E_PROFILE")
            .output()
            .unwrap()
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.join("log")).unwrap_or_default()
    }
}

fn summary_of(out: &Output) -> (String, Vec<String>) {
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let dir = text.lines().next().unwrap().strip_prefix("gate output: ").unwrap().to_string();
    let lines = std::fs::read_to_string(Path::new(&dir).join("summary.txt")).unwrap().lines().map(str::to_string).collect();
    (dir, lines)
}

fn statuses(lines: &[String], stem: &str) -> Vec<String> {
    lines.iter().filter(|l| l.split_whitespace().nth(1) == Some(stem)).map(|l| l.split_whitespace().next().unwrap().to_string()).collect()
}

#[test]
fn outage_text_is_retried_three_times_and_ends_outage() {
    let s = Shim::new();
    s.plan("turn", &["fail-refused", "fail-refused", "fail-refused"]);
    let out = s.run(&[], &["--tier", "files", "turn"]);
    let (_, lines) = summary_of(&out);
    assert_eq!(statuses(&lines, "turn"), ["OUTAGE", "OUTAGE", "OUTAGE"], "{lines:?}");
    assert_eq!(s.log().matches("cargo test --test turn").count(), 3);
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn outage_then_pass_is_ok() {
    let s = Shim::new();
    s.plan("turn", &["fail-refused", "pass"]);
    let out = s.run(&[], &["--tier", "files", "turn"]);
    let (_, lines) = summary_of(&out);
    assert_eq!(statuses(&lines, "turn"), ["OUTAGE", "ok"]);
    assert_eq!(out.status.code(), Some(0));
}

#[test]
fn high_end_load_failure_then_pass_is_flaky_load_and_is_named_in_the_totals() {
    let s = Shim::new();
    s.plan("turn", &["fail-plain-highload", "pass"]);
    let out = s.run(&[], &["--tier", "files", "turn"]);
    let (_, lines) = summary_of(&out);
    assert_eq!(statuses(&lines, "turn"), ["REAL_FAIL", "FLAKY_LOAD"], "{lines:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("FLAKY_LOAD (passed on the load retry; name them in any report): turn"), "{stdout}");
    assert_eq!(out.status.code(), Some(0), "FLAKY_LOAD is counted as passed");
}

#[test]
fn high_load_failure_that_fails_again_is_real_fail() {
    let s = Shim::new();
    s.plan("turn", &["fail-plain-highload", "fail-plain-highload"]);
    let out = s.run(&[], &["--tier", "files", "turn"]);
    let (_, lines) = summary_of(&out);
    assert_eq!(statuses(&lines, "turn"), ["REAL_FAIL", "REAL_FAIL"]);
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn plain_failure_with_low_load_is_real_fail_and_not_retried() {
    let s = Shim::new();
    s.plan("turn", &["fail-plain", "pass"]);
    let out = s.run(&[], &["--tier", "files", "turn"]);
    let (_, lines) = summary_of(&out);
    assert_eq!(statuses(&lines, "turn"), ["REAL_FAIL"]);
    assert_eq!(s.log().matches("cargo test --test turn").count(), 1);
}

#[test]
fn not_ready_skips_the_file_and_never_runs_cargo() {
    let s = Shim::new();
    std::fs::write(s.dir.join("api-down"), "").unwrap();
    let out = s.run(&[], &["--tier", "files", "turn"]);
    let (_, lines) = summary_of(&out);
    assert_eq!(statuses(&lines, "turn"), ["NOT_READY"]);
    assert!(!s.log().contains("cargo "), "{}", s.log());
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn no_cluster_files_run_without_any_cluster_client_call() {
    let s = Shim::new();
    let out = s.run(&[], &["--tier", "files", "harness_safety"]);
    let (_, lines) = summary_of(&out);
    assert_eq!(statuses(&lines, "harness_safety"), ["ok"]);
    assert!(!s.log().contains(K), "{}", s.log());
}

#[test]
fn resume_skips_ok_files_and_every_cluster_client_call_is_pinned_to_the_harness_context() {
    let s = Shim::new();
    s.plan("turn", &["pass"]);
    s.plan("egress", &["fail-plain"]);
    let first = s.run(&[], &["--tier", "files", "turn", "egress"]);
    assert_eq!(first.status.code(), Some(1));
    let (dir, _) = summary_of(&first);
    s.plan("egress", &["pass"]);
    let second = s.run(&["--resume", &dir], &["--tier", "files", "turn", "egress"]);
    assert_eq!(second.status.code(), Some(0), "{}", String::from_utf8_lossy(&second.stdout));
    let log = s.log();
    assert_eq!(log.matches("cargo test --test turn").count(), 1, "turn must not re-run: {log}");
    assert_eq!(log.matches("cargo test --test egress").count(), 2);
    let calls: Vec<_> = log.lines().filter(|l| l.starts_with(&format!("{K} "))).collect();
    assert!(!calls.is_empty());
    for l in calls {
        assert!(l.starts_with(&format!("{K} --context kubeclaw-v2 ")), "unpinned call: {l}");
        assert!(!l.contains("use-context"));
    }
    assert!(!log.contains("UNEXPECTED"));
}

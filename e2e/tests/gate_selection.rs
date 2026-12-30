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
/// The word is assembled so this file never spells it (the no-cluster scan allows it only in the six files it names).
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

/// Files whose curl probes run through `support::probe`. Each must keep its Job path (the first probe of a process is the
/// pod-creation and NetworkPolicy-admission canary, spec D14). Left on plain Jobs (single probe or concurrent pair per process, or
/// a non-curl image): egress, cred_positions, tunnel, attachments, secret_backends.
const PROBE_CONVERTED: &[&str] = &["public_egress", "capability_composition", "range_egress", "https_proxy", "tcp_entries", "admin_port_policy"];

/// What a converted file must show in code (comments stripped): the `support::probe(` call, a Job manifest, and a kubectl apply of it.
fn missing_canary_parts(source: &str) -> Vec<&'static str> {
    let code = strip_comment_lines(source);
    let apply = format!("{K}_apply");
    let mut missing = vec![];
    if !code.contains("support::probe(") {
        missing.push("support::probe(");
    }
    if !code.contains("kind: Job") {
        missing.push("a Job manifest");
    }
    if !code.contains(&apply) {
        missing.push("a kubectl apply of the Job");
    }
    missing
}

#[test]
fn every_converted_probe_file_keeps_its_job_canary() {
    for stem in PROBE_CONVERTED {
        let text = std::fs::read_to_string(e2e_root().join(format!("tests/{stem}.rs"))).unwrap();
        let missing = missing_canary_parts(&text);
        assert!(missing.is_empty(), "{stem}.rs routes probes through support::probe but lost: {missing:?}");
    }
}

#[test]
fn the_canary_scan_flags_a_missing_job_and_ignores_comments() {
    let ok = format!("fn r() {{ support::probe(&s, &sc, &[], || job()); }}\nconst M: &str = \"kind: Job\";\nfn j() {{ {K}_apply(M); }}");
    assert!(missing_canary_parts(&ok).is_empty());
    let no_job = "fn r() { support::probe(&s, &sc, &[], || Ok(String::new())); }";
    assert_eq!(missing_canary_parts(no_job).len(), 2);
    let only_comments = "// support::probe(\n// kind: Job\n";
    assert_eq!(missing_canary_parts(only_comments).len(), 3);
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
    for owner in support::BACKEND_OWNER_BINARIES {
        assert!(all.contains(*owner), "BACKEND_OWNER_BINARIES names {owner}, which is not a file in e2e/tests");
    }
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
        // the profile variables decide which files are selected (HA files, fixture files): tests pin them explicitly
        if k.starts_with("GATE_") || k.starts_with("KUBECLAW_E2E_") {
            cmd.env_remove(k);
        }
    }
}

fn gate(args: &[&str], changed: Option<&str>) -> Output {
    gate_env(args, changed, &[])
}

fn gate_env(args: &[&str], changed: Option<&str>, env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new("bash");
    cmd.arg(e2e_root().join("gate.sh")).arg("--dry-run").args(args);
    clear_gate_env(&mut cmd);
    // the host kernel's answer is pinned (a test that needs another one passes GATE_STATISTIC_MATCH in `env`)
    cmd.env("GATE_STATISTIC_MATCH", "present");
    cmd.envs(env.iter().copied());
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
            l if l.starts_with("dropped (") => {}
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

fn ha_stems() -> BTreeSet<String> {
    all_stems().into_iter().filter(|s| s.starts_with("ha_")).collect()
}

fn shard1_only() -> BTreeSet<String> {
    list("gate/shard1-only.txt").into_iter().collect()
}

fn single_coordinator() -> BTreeSet<String> {
    list("gate/single-coordinator.txt").into_iter().collect()
}

/// Every file of the profile's own cluster section: `ha` is KUBECLAW_E2E_COORDINATOR_REPLICAS=3 (it drops gate/single-coordinator.txt),
/// `fixtures` is KUBECLAW_E2E_HOST_FIXTURES=1 (the default).
fn cluster_for(ha: bool, fixtures: bool) -> BTreeSet<String> {
    let mut c: BTreeSet<String> = all_stems().difference(&no_cluster()).cloned().collect();
    if !ha {
        c = c.difference(&ha_stems()).cloned().collect();
    } else {
        c = c.difference(&single_coordinator()).cloned().collect();
    }
    if !fixtures {
        c = c.difference(&shard1_only()).cloned().collect();
    }
    c
}

fn cluster_all() -> BTreeSet<String> {
    cluster_for(false, true)
}

#[test]
fn full_is_every_file_and_the_no_cluster_section_comes_first() {
    let s = parse(&gate(&["--tier", "full"], None));
    assert_eq!(s.no_cluster.iter().cloned().collect::<BTreeSet<_>>(), no_cluster());
    assert_eq!(s.cluster.iter().cloned().collect::<BTreeSet<_>>(), cluster_all());
    assert_eq!(s.selected, all_stems().len() - ha_stems().len());
}

#[test]
fn ha_files_are_selected_only_on_the_ha_profile() {
    assert!(!ha_stems().is_empty(), "the HA profile has no ha_* file to select");
    for (replicas, ha) in [(None, false), (Some("1"), false), (Some("2"), false), (Some("3"), true)] {
        let env: Vec<(&str, &str)> = replicas.map(|r| ("KUBECLAW_E2E_COORDINATOR_REPLICAS", r)).into_iter().collect();
        let s = parse(&gate_env(&["--tier", "full"], None, &env));
        let got: BTreeSet<String> = s.cluster.iter().cloned().collect();
        assert_eq!(got.iter().filter(|x| x.starts_with("ha_")).cloned().collect::<BTreeSet<_>>(), if ha { ha_stems() } else { BTreeSet::new() }, "replicas {replicas:?}");
        assert_eq!(got, cluster_for(ha, true), "replicas {replicas:?}");
    }
    // a changed ha_ file selects itself only on the HA profile (the map's own stems are filtered the same way)
    let p = "e2e/tests/ha_strategy_switch.rs";
    let off = parse(&gate(&["--tier", "affected", "HEAD"], Some(p)));
    assert!(!off.cluster.contains(&"ha_strategy_switch".to_string()));
    let on = parse(&gate_env(&["--tier", "affected", "HEAD"], Some(p), &[("KUBECLAW_E2E_COORDINATOR_REPLICAS", "3")]));
    assert!(on.cluster.contains(&"ha_strategy_switch".to_string()));
    // asking for one by name where it cannot run is a usage error, not an empty green selection
    let out = gate(&["--tier", "files", "ha_strategy_switch"], None);
    assert_eq!(out.status.code(), Some(2));
    let out = gate_env(&["--tier", "files", "ha_strategy_switch"], None, &[("KUBECLAW_E2E_COORDINATOR_REPLICAS", "3")]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn a_fixture_less_profile_drops_and_names_the_shard1_only_files() {
    let out = gate_env(&["--tier", "full"], None, &[("KUBECLAW_E2E_HOST_FIXTURES", "0")]);
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let s = parse(&out);
    assert_eq!(s.cluster.iter().cloned().collect::<BTreeSet<_>>(), cluster_for(false, false));
    for stem in shard1_only() {
        assert!(!s.cluster.contains(&stem), "{stem} is shard-1-only but was selected on a fixture-less profile");
    }
    let line = text.lines().find(|l| l.starts_with("dropped (fixture-less")).expect("the dropped fixture files are named");
    for stem in shard1_only() {
        assert!(line.split_whitespace().any(|w| w == stem), "{stem} is not named in: {line}");
    }
    // the default profile drops nothing of the sort and prints no line about it
    let def = String::from_utf8_lossy(&gate(&["--tier", "full"], None).stdout).into_owned();
    assert!(!def.contains("dropped (fixture-less"));
    // both filters together: the HA profile is fixture-less
    let both = parse(&gate_env(
        &["--tier", "full"],
        None,
        &[("KUBECLAW_E2E_HOST_FIXTURES", "0"), ("KUBECLAW_E2E_COORDINATOR_REPLICAS", "3")],
    ));
    assert_eq!(both.cluster.iter().cloned().collect::<BTreeSet<_>>(), cluster_for(true, false));
    // asking for a fixture file by name on a fixture-less profile is refused
    let out = gate_env(&["--tier", "files", "irc"], None, &[("KUBECLAW_E2E_HOST_FIXTURES", "0")]);
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn the_ha_profile_drops_and_names_the_single_coordinator_files() {
    let single = single_coordinator();
    // the seed of the R11b fix wave: every `replica_*` file and the three single-mode coordinator files
    for s in ["singleton_lock", "restart_recovery", "graceful_shutdown"] {
        assert!(single.contains(s), "{s} is not in gate/single-coordinator.txt");
    }
    for s in all_stems().into_iter().filter(|s| s.starts_with("replica_")) {
        assert!(single.contains(&s), "{s} switches the profile to two replicas but is not in gate/single-coordinator.txt");
    }
    for s in &single {
        assert!(all_stems().contains(s), "gate/single-coordinator.txt names {s}, which is not a file in e2e/tests");
        assert!(!no_cluster().contains(s) && !s.starts_with("ha_"), "{s} is no single-coordinator cluster file");
    }
    let env = [("KUBECLAW_E2E_COORDINATOR_REPLICAS", "3"), ("KUBECLAW_E2E_HOST_FIXTURES", "0")];
    let out = gate_env(&["--tier", "full"], None, &env);
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let s = parse(&out);
    for stem in &single {
        assert!(!s.cluster.contains(stem), "{stem} was selected on the HA profile");
    }
    let line = text.lines().find(|l| l.starts_with("dropped (HA profile")).expect("the dropped single-coordinator files are named");
    let named: BTreeSet<String> = line.split(": ").nth(1).unwrap().split_whitespace().map(str::to_string).collect();
    assert_eq!(named, single, "{line}");
    // every other profile selects them and prints no such line
    for replicas in ["1", "2"] {
        let out = gate_env(&["--tier", "full"], None, &[("KUBECLAW_E2E_COORDINATOR_REPLICAS", replicas)]);
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(!text.contains("dropped (HA profile"), "{text}");
        let s = parse(&out);
        for stem in &single {
            assert!(s.cluster.contains(stem), "{stem} not selected with {replicas} replica(s)");
        }
    }
    // asking for one by name on the HA profile is refused, not silently emptied
    let out = gate_env(&["--tier", "files", "singleton_lock"], None, &env);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("gate/single-coordinator.txt"));
}

fn replica_stems() -> BTreeSet<String> {
    all_stems().into_iter().filter(|s| s.starts_with("replica_")).collect()
}

fn dropped_line<'a>(text: &'a str, reason: &str) -> Option<&'a str> {
    text.lines().find(|l| l.starts_with(&format!("dropped ({reason}")))
}

/// On a kernel without the iptables statistic match the `replica_*` files (and the HA run's `ha_*` files) are dropped and named,
/// not failed; a probe that cannot answer drops them with its own reason; KUBECLAW_E2E_ALLOW_NO_XT_STATISTIC=1 keeps them.
#[test]
fn a_kernel_without_the_statistic_match_drops_and_names_the_multi_replica_files() {
    let replicas = replica_stems();
    assert_eq!(replicas.len(), 8, "{replicas:?}");
    for (answer, reason) in [
        ("missing", "node kernel lacks the iptables statistic match"),
        ("unknown", "could not probe the node kernel for the iptables statistic match"),
    ] {
        let out = gate_env(&["--tier", "full"], None, &[("GATE_STATISTIC_MATCH", answer)]);
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let s = parse(&out);
        for stem in &replicas {
            assert!(!s.cluster.contains(stem), "{stem} selected with the match {answer}");
        }
        assert_eq!(s.cluster.iter().cloned().collect::<BTreeSet<_>>(), cluster_all().difference(&replicas).cloned().collect());
        let line = dropped_line(&text, reason).unwrap_or_else(|| panic!("no named drop line: {text}"));
        assert!(line.contains("set KUBECLAW_E2E_ALLOW_NO_XT_STATISTIC=1 to run them"), "{line}");
        let named: BTreeSet<String> = line.split("): ").nth(1).unwrap().split_whitespace().map(str::to_string).collect();
        assert_eq!(named, replicas, "{line}");
        // asking for one by name is refused with the override named, never silently emptied
        let out = gate_env(&["--tier", "files", "replica_recovery"], None, &[("GATE_STATISTIC_MATCH", answer)]);
        assert_eq!(out.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&out.stderr).contains("KUBECLAW_E2E_ALLOW_NO_XT_STATISTIC=1"));
        // a selection without any of them does not mention it
        let out = gate_env(&["--tier", "files", "irc"], None, &[("GATE_STATISTIC_MATCH", answer)]);
        assert!(!String::from_utf8_lossy(&out.stdout).contains("statistic"), "{}", String::from_utf8_lossy(&out.stdout));
    }
    // the HA profile cannot be brought up on such a kernel: the gate exits 2 with the reason for any selection, even one without
    // an ha_* file, instead of running the other files against no HA cluster; the override and a present match select as before
    for answer in ["missing", "unknown"] {
        for tier in [vec!["--tier", "full"], vec!["--tier", "files", "turn"]] {
            let env = [("KUBECLAW_E2E_COORDINATOR_REPLICAS", "3"), ("KUBECLAW_E2E_HOST_FIXTURES", "0"), ("GATE_STATISTIC_MATCH", answer)];
            let out = gate_env(&tier, None, &env);
            assert_eq!(out.status.code(), Some(2), "{answer} {tier:?}: {}", String::from_utf8_lossy(&out.stdout));
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(err.contains("iptables statistic match") && err.contains("HA profile"), "{err}");
            assert!(err.contains("KUBECLAW_E2E_ALLOW_NO_XT_STATISTIC=1"), "{err}");
            assert!(out.stdout.is_empty(), "nothing is selected: {}", String::from_utf8_lossy(&out.stdout));
        }
    }
    for extra in [vec![("GATE_STATISTIC_MATCH", "present")], vec![("GATE_STATISTIC_MATCH", "missing"), ("KUBECLAW_E2E_ALLOW_NO_XT_STATISTIC", "1")]] {
        let mut env = vec![("KUBECLAW_E2E_COORDINATOR_REPLICAS", "3"), ("KUBECLAW_E2E_HOST_FIXTURES", "0")];
        env.extend(extra.iter().copied());
        let s = parse(&gate_env(&["--tier", "full"], None, &env));
        assert_eq!(s.cluster.iter().filter(|c| c.starts_with("ha_")).cloned().collect::<BTreeSet<_>>(), ha_stems(), "{extra:?}");
    }
    // the override: everything runs as before, and the probe answer is not even consulted (an invalid one would be refused)
    for answer in ["missing", "bogus"] {
        let out = gate_env(&["--tier", "full"], None, &[("GATE_STATISTIC_MATCH", answer), ("KUBECLAW_E2E_ALLOW_NO_XT_STATISTIC", "1")]);
        assert!(!String::from_utf8_lossy(&out.stdout).contains("statistic"));
        assert_eq!(parse(&out).cluster.iter().cloned().collect::<BTreeSet<_>>(), cluster_all());
    }
    let out = gate_env(&["--tier", "full"], None, &[("GATE_STATISTIC_MATCH", "bogus")]);
    assert_eq!(out.status.code(), Some(2));
    // the totals of a real run repeat the line
    let gate = std::fs::read_to_string(e2e_root().join("gate.sh")).unwrap();
    let totals = &gate[gate.find("echo \"== totals\"").unwrap()..];
    assert!(totals.contains("echo \"$STAT_DROP_LINE\""), "the totals must name the dropped files");
}

#[test]
fn every_ha_file_is_in_whole_file_retry() {
    let whole: BTreeSet<_> = list("gate/whole-file-retry.txt").into_iter().collect();
    for s in ha_stems() {
        assert!(whole.contains(&s), "{s} is an ha_ file (restarts, rollouts) but is not in gate/whole-file-retry.txt");
    }
    // the baseline has a line for each, so the full-tier comparison and refresh-baseline know it
    let base: BTreeSet<String> = std::fs::read_to_string(e2e_root().join("gate/baseline-durations.txt"))
        .unwrap()
        .lines()
        .filter_map(|l| l.split_whitespace().nth(1).map(str::to_string))
        .collect();
    for s in ha_stems() {
        assert!(base.contains(&s), "{s} has no line in gate/baseline-durations.txt (an estimate until a gate run measures it)");
    }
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
    assert_eq!(s.no_cluster.iter().cloned().collect::<BTreeSet<_>>(), no_cluster());
}

#[test]
fn editing_a_no_cluster_test_file_does_not_add_the_smoke_set() {
    for p in ["e2e/tests/docs_tool_scratch.rs", "e2e/tests/install_render.rs"] {
        let s = parse(&gate(&["--tier", "affected", "HEAD"], Some(p)));
        assert!(s.cluster.is_empty(), "{p}: {:?}", s.cluster);
    }
}

#[test]
fn an_unknown_base_ref_is_a_usage_error_not_an_empty_selection() {
    let out = gate(&["--tier", "affected", "no-such-ref-xyz"], None);
    assert_eq!(out.status.code(), Some(2), "{}", String::from_utf8_lossy(&out.stdout));
    assert!(String::from_utf8_lossy(&out.stderr).contains("unknown base ref"));
}

#[test]
fn out_and_resume_together_are_refused() {
    let out = gate(&["--out", "/tmp/a", "--resume", "/tmp/b", "--tier", "smoke"], None);
    assert_eq!(out.status.code(), Some(2));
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
case "$*" in *"--example seed_signing_key"*)
  [ -e "$SHIM_DIR/seed-fail" ] && { echo "error: seeding failed"; exit 1; }
  rm -f "$SHIM_DIR/no-secret"; echo "seed_signing_key: BringUp(NoMarker)"; exit 0 ;;
esac
stem=""; prev=""
for a in "$@"; do [ "$prev" = --test ] && stem="$a"; prev="$a"; done
if [ -n "$KUBECLAW_E2E_RUN_DIR" ]; then
  for p in $(cat "$SHIM_DIR/watch" "$SHIM_DIR/planted" 2>/dev/null); do
    if [ -n "$(tr -d '\0' < /proc/$p/cmdline 2>/dev/null)" ]; then echo "pf-alive-at-cargo $p" >> "$SHIM_LOG"; else echo "pf-dead-at-cargo $p" >> "$SHIM_LOG"; fi
  done
  if [ -e "$SHIM_DIR/plant" ]; then
    bash -c 'exec -a "@K@ --context kubeclaw-e2e port-forward" sleep 60' >/dev/null 2>&1 &
    echo $! >> "$KUBECLAW_E2E_RUN_DIR/port-forward.pids"; echo "$!" >> "$SHIM_DIR/planted"; echo "$!" > "$SHIM_DIR/planted.$stem"
  fi
fi
planf="$SHIM_DIR/plan.$stem"
step=$(head -n1 "$planf" 2>/dev/null); sed -i 1d "$planf" 2>/dev/null
case "$step" in
  build-fail) echo "error: could not compile \`kubeclaw-e2e\`"; exit 101 ;;
  fail-outage) touch "$SHIM_DIR/api-down"; (sleep 1; rm -f "$SHIM_DIR/api-down") >/dev/null 2>&1 & echo "error: The connection to the server 127.0.0.1:8443 was refused"; echo "test result: FAILED. 1 passed; 2 failed; 0 ignored; 0 measured"; exit 101 ;;
  fail-refused) echo "error: connection refused (an assertion about blocked egress)"; echo "test result: FAILED. 1 passed; 2 failed; 0 ignored; 0 measured"; exit 101 ;;
  fail-outage-named) touch "$SHIM_DIR/api-down"; (sleep 1; rm -f "$SHIM_DIR/api-down") >/dev/null 2>&1 & echo "error: The connection to the server 127.0.0.1:8443 was refused"; echo "test t::alpha ... ok"; echo "test t::beta ... FAILED"; echo "test t::gamma - should panic ... FAILED"; echo "test result: FAILED. 1 passed; 2 failed; 1 ignored; 0 measured"; exit 101 ;;
  fail-named-highload) echo "20.00 20 20 1" > "$GATE_LOADAVG_FILE"; echo "test t::beta ... FAILED"; echo "test result: FAILED. 4 passed; 1 failed; 2 ignored; 0 measured"; exit 101 ;;
  fail-named-count-mismatch) echo "20.00 20 20 1" > "$GATE_LOADAVG_FILE"; echo "test t::beta ... FAILED"; echo "thread panicked outside a test"; echo "test result: FAILED. 4 passed; 3 failed; 0 ignored; 0 measured"; exit 101 ;;
  fail-named-always) echo "test t::beta ... FAILED"; echo "test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured"; exit 101 ;;
  slow) echo "start $stem" >> "$SHIM_LOG"; sleep "${SHIM_SLOW:-2}" & sp=$!; echo $sp >> "$SHIM_DIR/sleepers"; wait $sp
     if [ -e "$SHIM_DIR/planted.$stem" ]; then p=$(cat "$SHIM_DIR/planted.$stem"); if [ -n "$(tr -d '\0' < /proc/$p/cmdline 2>/dev/null)" ]; then echo "own-forward-alive $stem" >> "$SHIM_LOG"; else echo "own-forward-dead $stem" >> "$SHIM_LOG"; fi; fi
     echo "end $stem" >> "$SHIM_LOG"; echo "test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured"; exit 0 ;;
  slow-ignore-int) echo "start $stem" >> "$SHIM_LOG"; bash -c 'trap "" INT TERM; sleep 30 & echo $! >> "$SHIM_DIR/sleepers"; wait'; echo "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured"; exit 0 ;;
  fail-plain) echo "assertion failed: x"; echo "test result: FAILED. 1 passed; 2 failed; 0 ignored; 0 measured"; exit 101 ;;
  fail-plain-highload) echo "20.00 20 20 1" > "$GATE_LOADAVG_FILE"; echo "assertion failed: y"; echo "test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured"; exit 101 ;;
  *) echo "1.00 1 1 1" > "$GATE_LOADAVG_FILE"
     case "$*" in *--exact*)
       n=0; seen=""; for a in "$@"; do [ -n "$seen" ] && n=$((n+1)); [ "$a" = --exact ] && seen=1; done
       [ -e "$SHIM_DIR/exact-runs-none" ] && n=0
       echo "test result: ok. $n passed; 0 failed; 0 ignored; 0 measured; 0 filtered out"; exit 0 ;;
     esac
     echo "test result: ok. 3 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out"; exit 0 ;;
esac
"#;
        let kubectl = r#"#!/bin/sh
echo "@K@ $*" >> "$SHIM_LOG"
case "$*" in *use-context*) echo "UNEXPECTED $*" >> "$SHIM_LOG"; exit 99 ;; esac
if [ -e "$SHIM_DIR/api-down" ]; then echo "The connection to the server 127.0.0.1:8443 was refused" >&2; exit 1; fi
case "$*" in *"get secret broker-signing-key"*)
  [ -e "$SHIM_DIR/no-secret" ] && { echo 'Error from server (NotFound): secrets "broker-signing-key" not found' >&2; exit 1; }
  [ -e "$SHIM_DIR/secret-forbidden" ] && { echo 'Error from server (Forbidden): secrets "broker-signing-key" is forbidden' >&2; exit 1; } ;;
esac
exit 0
"#;
        for (name, body) in [("cargo", cargo.replace("@K@", K)), (K, kubectl.replace("@K@", K))] {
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
        self.run_with(extra, tier_args, &[], None)
    }

    /// A PATH holding the shims first and only the named real tools after them (so a tool can be absent).
    fn bare_path(&self, with: &[&str]) -> String {
        let bin = self.dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        for tool in [
            "bash", "grep", "awk", "sort", "comm", "cut", "sed", "date", "mkdir", "touch", "cat", "tail", "head", "wc", "basename", "dirname", "git", "tr",
            "uniq", "sleep", "rm", "nice", "env",
        ] {
            let real = std::env::var("PATH").unwrap().split(':').map(|d| Path::new(d).join(tool)).find(|p| p.exists()).unwrap();
            let _ = std::os::unix::fs::symlink(real, bin.join(tool));
        }
        for shim in with {
            let _ = std::os::unix::fs::symlink(self.dir.join(shim), bin.join(shim));
        }
        bin.display().to_string()
    }

    fn run_with(&self, extra: &[&str], tier_args: &[&str], envs: &[(&str, &str)], path_override: Option<String>) -> Output {
        self.command(extra, tier_args, envs, path_override, true).output().unwrap()
    }

    /// The gate command; `with_out` false leaves --out off (the default per-profile directory under TMPDIR=<shim dir>).
    fn command(&self, extra: &[&str], tier_args: &[&str], envs: &[(&str, &str)], path_override: Option<String>, with_out: bool) -> Command {
        let path = path_override.unwrap_or_else(|| format!("{}:{}", self.dir.display(), std::env::var("PATH").unwrap()));
        let mut cmd = Command::new("bash");
        clear_gate_env(&mut cmd);
        // Each shim run owns its output directory (the default one is named by the second and would collide across parallel tests).
        let out_dir = self.dir.join(format!("out-{}", N.fetch_add(1, Ordering::SeqCst)));
        cmd.arg(e2e_root().join("gate.sh"));
        if with_out && !extra.contains(&"--resume") {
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
            .env("TMPDIR", &self.dir)
            // never the real gates' directory: harness-lib would otherwise take XDG_RUNTIME_DIR and reap their forwards
            .env("KUBECLAW_E2E_RUN_DIR", self.dir.join("rundir"))
            .env("GATE_STATISTIC_MATCH", "present")
            .envs(envs.iter().copied());
        cmd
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
    s.plan("turn", &["fail-outage", "fail-outage", "fail-outage"]);
    let out = s.run(&[], &["--tier", "files", "turn"]);
    let (_, lines) = summary_of(&out);
    assert_eq!(statuses(&lines, "turn"), ["OUTAGE", "OUTAGE", "OUTAGE"], "{lines:?}");
    assert_eq!(s.log().matches("cargo test --test turn").count(), 3);
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn outage_then_pass_is_ok() {
    let s = Shim::new();
    s.plan("turn", &["fail-outage", "pass"]);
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
        assert!(l.starts_with(&format!("{K} --context kubeclaw-e2e ")), "unpinned call: {l}");
        assert!(!l.contains("use-context"));
    }
    assert!(!log.contains("UNEXPECTED"));
}

#[test]
fn refused_text_with_a_ready_cluster_is_a_real_failure_not_an_outage() {
    let s = Shim::new();
    s.plan("turn", &["fail-refused", "pass"]);
    let out = s.run(&[], &["--tier", "files", "turn"]);
    let (_, lines) = summary_of(&out);
    assert_eq!(statuses(&lines, "turn"), ["REAL_FAIL"], "{lines:?}");
    assert_eq!(s.log().matches("cargo test --test turn").count(), 1);
}

#[test]
fn a_load_limit_of_zero_disables_the_load_check_and_the_load_retry() {
    let s = Shim::new();
    std::fs::write(s.dir.join("loadavg"), "20.00 20 20 1\n").unwrap();
    s.plan("turn", &["fail-plain-highload", "pass"]);
    let out = s.run_with(&[], &["--tier", "files", "turn"], &[("GATE_MAX_LOAD", "0")], None);
    let (_, lines) = summary_of(&out);
    assert_eq!(statuses(&lines, "turn"), ["REAL_FAIL"], "{lines:?}");
    assert_eq!(s.log().matches("cargo test --test turn").count(), 1);
}

#[test]
fn a_build_failure_is_no_result_not_retried_and_fails_the_run() {
    let s = Shim::new();
    s.plan("harness_safety", &["build-fail", "pass"]);
    let out = s.run(&[], &["--tier", "files", "harness_safety"]);
    let (_, lines) = summary_of(&out);
    assert_eq!(statuses(&lines, "harness_safety"), ["NO_RESULT"], "{lines:?}");
    assert_eq!(s.log().matches("cargo test --test harness_safety").count(), 1);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout).contains("NO_RESULT (cargo produced no test result; build failure?): harness_safety"));
}

#[test]
fn missing_cargo_is_a_preflight_error() {
    let s = Shim::new();
    let out = s.run_with(&[], &["--tier", "files", "harness_safety"], &[], Some(s.bare_path(&[])));
    assert_eq!(out.status.code(), Some(2), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stderr).contains("cargo is not on PATH"));
}

#[test]
fn missing_cluster_client_is_a_preflight_error_only_when_cluster_files_are_selected() {
    let s = Shim::new();
    let path = s.bare_path(&["cargo"]);
    let out = s.run_with(&[], &["--tier", "files", "turn"], &[], Some(path.clone()));
    assert_eq!(out.status.code(), Some(2), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(s.log().is_empty(), "nothing may run: {}", s.log());
    let out = s.run_with(&[], &["--tier", "files", "harness_safety"], &[], Some(path));
    assert_eq!(out.status.code(), Some(0), "no-cluster only needs cargo: {}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn a_torn_last_summary_line_does_not_count_as_done_on_resume() {
    let s = Shim::new();
    let dir = s.dir.join("resume-dir");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("summary.txt"), "ok turn attempt=1 secs=5").unwrap();
    let out = s.run(&["--resume", dir.to_str().unwrap()], &["--tier", "files", "turn"]);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stdout));
    assert_eq!(s.log().matches("cargo test --test turn").count(), 1, "the torn file must re-run");
    let text = std::fs::read_to_string(dir.join("summary.txt")).unwrap();
    assert!(text.lines().count() == 2 && text.lines().last().unwrap().starts_with("ok turn attempt=2 "), "{text:?}");
}

#[test]
fn an_unfinished_selection_never_exits_zero() {
    let s = Shim::new();
    let dir = s.dir.join("resume-empty");
    std::fs::create_dir_all(&dir).unwrap();
    // every selected file is "skipped" only when valid; a garbage summary with a status word must not satisfy the gate
    std::fs::write(dir.join("summary.txt"), "WAT turn\n").unwrap();
    s.plan("turn", &["fail-plain"]);
    let out = s.run(&["--resume", dir.to_str().unwrap()], &["--tier", "files", "turn"]);
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn the_first_not_ready_file_ends_the_cluster_section_at_once() {
    let s = Shim::new();
    std::fs::write(s.dir.join("api-down"), "").unwrap();
    let t0 = std::time::Instant::now();
    let out = s.run(&[], &["--tier", "files", "turn", "egress", "registry"]);
    let (dir, lines) = summary_of(&out);
    for stem in ["turn", "egress", "registry"] {
        assert_eq!(statuses(&lines, stem), ["NOT_READY"], "{lines:?}");
    }
    assert!(!s.log().contains("cargo "));
    assert!(t0.elapsed().as_secs() < 8, "only one readiness timeout (3 s in fast mode) may be spent: {:?}", t0.elapsed());
    assert!(String::from_utf8_lossy(&out.stdout).contains(&format!("--resume {dir}")));
    assert_eq!(out.status.code(), Some(1));
}


// ---------- recorded port-forwards are reaped (R-16) ----------

fn spawn_orphan_forward() -> std::process::Child {
    // argv[0] carries the whole client-looking command line, which is what harness_stop_port_forwards matches before it kills.
    Command::new("bash").args(["-c", &format!("exec -a '{K} --context kubeclaw-e2e port-forward' sleep 60")]).spawn().unwrap()
}

fn alive(pid: u32) -> bool {
    std::fs::read(format!("/proc/{pid}/cmdline")).map(|b| !b.is_empty()).unwrap_or(false)
}

fn wait_dead(pid: u32) -> bool {
    for _ in 0..50 {
        if !alive(pid) {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    false
}

fn run_dir(s: &Shim) -> PathBuf {
    let d = s.dir.join("run");
    std::fs::create_dir_all(&d).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
    d
}

#[test]
fn recorded_port_forwards_are_reaped_before_the_first_file_and_after_every_file_even_a_failing_one() {
    let s = Shim::new();
    let rd = run_dir(&s);
    let mut pre = spawn_orphan_forward();
    std::fs::write(rd.join("port-forward.pids"), format!("{}\n", pre.id())).unwrap();
    std::fs::write(s.dir.join("watch"), format!("{}\n", pre.id())).unwrap();
    std::fs::write(s.dir.join("plant"), "").unwrap();
    s.plan("turn", &["build-fail"]);
    s.plan("egress", &["pass"]);
    let out = s.run_with(&[], &["--tier", "files", "turn", "egress"], &[("KUBECLAW_E2E_RUN_DIR", rd.to_str().unwrap())], None);
    let _ = pre.wait();
    let log = s.log();
    assert!(log.contains(&format!("pf-dead-at-cargo {}", pre.id())), "the pre-existing orphan must be gone before the first cargo run: {log}");
    assert!(!log.contains("pf-alive-at-cargo"), "a forward from an earlier file survived into the next file: {log}");
    let planted: Vec<u32> = std::fs::read_to_string(s.dir.join("planted")).unwrap().lines().map(|l| l.trim().parse().unwrap()).collect();
    assert_eq!(planted.len(), 2, "{log}");
    for p in planted {
        assert!(wait_dead(p), "forward {p} planted during a file was not reaped: {}", String::from_utf8_lossy(&out.stdout));
    }
}

#[test]
fn the_reap_runs_on_the_exit_path_with_no_file_run_and_a_dry_run_leaves_forwards_alone() {
    let s = Shim::new();
    let rd = run_dir(&s);
    let mut orphan = spawn_orphan_forward();
    std::fs::write(rd.join("port-forward.pids"), format!("{}\n", orphan.id())).unwrap();
    let envs = [("KUBECLAW_E2E_RUN_DIR", rd.to_str().unwrap())];
    let dry = s.run_with(&["--dry-run"], &["--tier", "files", "turn"], &envs, None);
    assert_eq!(dry.status.code(), Some(0));
    assert!(alive(orphan.id()), "--dry-run must not reap");
    // a no-cluster-only run reaps at start and on the EXIT trap
    let out = s.run_with(&[], &["--tier", "files", "harness_safety"], &envs, None);
    assert_eq!(out.status.code(), Some(0));
    let _ = orphan.wait();
    assert!(!alive(orphan.id()));
}

// ---------- seeding the signing key on a fresh cluster ----------

fn seed_runs(log: &str) -> usize {
    log.lines().filter(|l| l.starts_with("cargo ") && l.contains("--example seed_signing_key")).count()
}

#[test]
fn a_fresh_cluster_is_seeded_once_before_the_first_cluster_file() {
    let s = Shim::new();
    std::fs::write(s.dir.join("no-secret"), "").unwrap();
    let out = s.run(&[], &["--tier", "files", "turn", "egress", "harness_safety"]);
    let log = s.log();
    assert_eq!(seed_runs(&log), 1, "{log}");
    let seed = log.find("--example seed_signing_key").unwrap();
    let first_cluster = log.find("cargo test --test egress").unwrap();
    // the no-cluster section runs concurrently, so only the seed-before-first-cluster-file order is defined
    assert!(log.contains("cargo test --test harness_safety"), "{log}");
    assert!(seed < first_cluster, "seed before the first cluster file: {log}");
    let (_, lines) = summary_of(&out);
    assert_eq!(statuses(&lines, "egress"), ["ok"]);
    assert_eq!(statuses(&lines, "turn"), ["ok"]);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stdout));
}

#[test]
fn an_apiserver_hiccup_at_the_seed_check_does_not_skip_the_seed() {
    // Seen on a loaded host with four clusters: /readyz failed once at the seed check, the seed was never retried, and
    // every cluster file of that shard ended NOT_READY. The check must stay undecided and be retried by wait_ready.
    let s = Shim::new();
    std::fs::write(s.dir.join("no-secret"), "").unwrap();
    std::fs::write(s.dir.join("api-down"), "").unwrap();
    let down = s.dir.join("api-down");
    let t = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(1500));
        let _ = std::fs::remove_file(down);
    });
    let out = s.run(&[], &["--tier", "files", "turn", "egress"]);
    t.join().unwrap();
    let log = s.log();
    assert_eq!(seed_runs(&log), 1, "seeded once the apiserver answered: {log}");
    let (_, lines) = summary_of(&out);
    assert_eq!(statuses(&lines, "turn"), ["ok"], "{lines:?}");
    assert_eq!(statuses(&lines, "egress"), ["ok"], "{lines:?}");
}

#[test]
fn a_seeded_cluster_is_never_reseeded() {
    let s = Shim::new();
    let out = s.run(&[], &["--tier", "files", "turn", "egress"]);
    assert_eq!(seed_runs(&s.log()), 0, "{}", s.log());
    assert!(s.log().contains("get secret broker-signing-key"), "the check runs: {}", s.log());
    assert_eq!(out.status.code(), Some(0));
}

#[test]
fn a_no_cluster_run_or_a_dry_run_never_checks_or_seeds() {
    let s = Shim::new();
    std::fs::write(s.dir.join("no-secret"), "").unwrap();
    let out = s.run(&[], &["--tier", "files", "harness_safety"]);
    assert_eq!(out.status.code(), Some(0));
    let dry = s.run(&["--dry-run"], &["--tier", "files", "turn"]);
    assert_eq!(dry.status.code(), Some(0));
    let log = s.log();
    assert_eq!(seed_runs(&log), 0, "{log}");
    assert!(!log.contains("get secret"), "{log}");
}

#[test]
fn a_secret_error_other_than_not_found_never_seeds() {
    let s = Shim::new();
    std::fs::write(s.dir.join("secret-forbidden"), "").unwrap();
    let out = s.run(&[], &["--tier", "files", "turn"]);
    assert_eq!(seed_runs(&s.log()), 0, "{}", s.log());
    let (_, lines) = summary_of(&out);
    assert_eq!(statuses(&lines, "turn"), ["ok"], "the readiness probe still decides: {lines:?}");
}

#[test]
fn a_failed_seed_is_reported_and_left_to_the_readiness_probe() {
    let s = Shim::new();
    std::fs::write(s.dir.join("no-secret"), "").unwrap();
    std::fs::write(s.dir.join("seed-fail"), "").unwrap();
    let out = s.run(&[], &["--tier", "files", "turn", "egress"]);
    assert_eq!(seed_runs(&s.log()), 1, "tried once, not once per file: {}", s.log());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("seeding broker-signing-key failed"), "{stderr}");
    let (_, lines) = summary_of(&out);
    // The shim's readiness probe answers ready, so the files still run: a failed seed is never itself a verdict.
    assert_eq!(statuses(&lines, "egress"), ["ok"], "{lines:?}");
}

// ---------- retries rerun only the failed tests ----------

fn last_record(lines: &[String], stem: &str) -> String {
    lines.iter().rev().find(|l| l.split_whitespace().nth(1) == Some(stem)).cloned().unwrap_or_default()
}

fn cargo_calls(s: &Shim, stem: &str) -> Vec<String> {
    s.log().lines().filter(|l| l.starts_with(&format!("cargo test --test {stem} "))).map(str::to_string).collect()
}

#[test]
fn an_outage_retry_reruns_only_the_failed_tests_and_the_counts_are_merged() {
    let s = Shim::new();
    s.plan("turn", &["fail-outage-named", "pass"]);
    let out = s.run(&[], &["--tier", "files", "turn"]);
    let (_, lines) = summary_of(&out);
    assert_eq!(statuses(&lines, "turn"), ["OUTAGE", "ok"], "{lines:?}");
    let calls = cargo_calls(&s, "turn");
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(!calls[0].contains("--exact"), "{calls:?}");
    // `- should panic` is stripped; names keep their order
    assert!(calls[1].ends_with("-- --test-threads=1 --exact t::beta t::gamma"), "{calls:?}");
    let rec = last_record(&lines, "turn");
    // 1 passed in the whole-file attempt + 2 in the rerun; the whole-file attempt's 1 ignored is kept
    assert!(rec.contains("passed=3 failed=0 ignored=1") && rec.contains("retry=partial"), "{rec}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("tests: passed=3 failed=0 ignored=1"), "{stdout}");
    assert_eq!(out.status.code(), Some(0));
}

#[test]
fn the_load_retry_reruns_only_the_failed_test_and_is_flaky_load() {
    let s = Shim::new();
    s.plan("turn", &["fail-named-highload", "pass"]);
    let out = s.run(&[], &["--tier", "files", "turn"]);
    let (_, lines) = summary_of(&out);
    assert_eq!(statuses(&lines, "turn"), ["REAL_FAIL", "FLAKY_LOAD"], "{lines:?}");
    assert!(cargo_calls(&s, "turn")[1].ends_with("--exact t::beta"));
    assert!(last_record(&lines, "turn").contains("passed=5 failed=0 ignored=2"), "{lines:?}");
    assert_eq!(out.status.code(), Some(0));
}

#[test]
fn owner_and_teardown_files_are_retried_whole() {
    for stem in ["secret_backends", "capability_user_credentials", "capability_health"] {
        let s = Shim::new();
        s.plan(stem, &["fail-outage-named", "pass"]);
        let out = s.run(&[], &["--tier", "files", stem]);
        let calls = cargo_calls(&s, stem);
        assert_eq!(calls.len(), 2, "{stem}: {calls:?}");
        assert!(calls.iter().all(|c| !c.contains("--exact")), "{stem} must be rerun whole: {calls:?}");
        let (_, lines) = summary_of(&out);
        assert!(last_record(&lines, stem).contains("passed=3 failed=0 ignored=1") && !last_record(&lines, stem).contains("retry="), "{lines:?}");
    }
}

#[test]
fn unparsable_failures_fall_back_to_the_whole_file() {
    // no `test x ... FAILED` lines at all (the existing fail-outage step), and a name count that differs from the result line's failed count
    for step in ["fail-outage", "fail-named-count-mismatch"] {
        let s = Shim::new();
        s.plan("turn", &[step, "pass"]);
        let out = s.run(&[], &["--tier", "files", "turn"]);
        let calls = cargo_calls(&s, "turn");
        assert_eq!(calls.len(), 2, "{step}: {calls:?}");
        assert!(calls.iter().all(|c| !c.contains("--exact")), "{step}: {calls:?}");
        let (_, lines) = summary_of(&out);
        assert!(last_record(&lines, "turn").contains("passed=3 failed=0 ignored=1"), "{step}: {lines:?}");
        assert_eq!(out.status.code(), Some(0));
    }
}

#[test]
fn a_partial_rerun_that_selects_other_than_the_named_tests_is_not_trusted() {
    let s = Shim::new();
    std::fs::write(s.dir.join("exact-runs-none"), "").unwrap();
    s.plan("turn", &["fail-named-highload", "pass"]);
    let out = s.run(&[], &["--tier", "files", "turn"]);
    let calls = cargo_calls(&s, "turn");
    assert_eq!(calls.len(), 3, "{calls:?}");
    assert!(calls[1].contains("--exact") && !calls[2].contains("--exact"), "{calls:?}");
    let (_, lines) = summary_of(&out);
    assert_eq!(statuses(&lines, "turn"), ["REAL_FAIL", "REAL_FAIL", "FLAKY_LOAD"], "{lines:?}");
    assert!(last_record(&lines, "turn").contains("passed=3 failed=0 ignored=1"), "{lines:?}");
}

#[test]
fn a_still_failing_partial_rerun_reports_only_its_own_failures() {
    let s = Shim::new();
    s.plan("turn", &["fail-named-highload", "fail-named-always"]);
    let out = s.run(&[], &["--tier", "files", "turn"]);
    let (_, lines) = summary_of(&out);
    assert_eq!(statuses(&lines, "turn"), ["REAL_FAIL", "REAL_FAIL"], "{lines:?}");
    // 4 passed earlier + 0 now; 1 still failing; 2 ignored
    assert!(last_record(&lines, "turn").contains("passed=4 failed=1 ignored=2"), "{lines:?}");
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn every_file_with_a_zz_teardown_is_listed_for_whole_file_retry() {
    let whole: BTreeSet<_> = list("gate/whole-file-retry.txt").into_iter().collect();
    for s in &whole {
        assert!(all_stems().contains(s), "whole-file-retry.txt names {s}, which is not a file in e2e/tests");
        assert!(!no_cluster().contains(s), "{s} is a no-cluster file; retries only apply to cluster files");
    }
    for owner in support::BACKEND_OWNER_BINARIES {
        assert!(whole.contains(*owner), "owner file {owner} must be retried whole");
    }
    for stem in all_stems() {
        let src = std::fs::read_to_string(e2e_root().join(format!("tests/{stem}.rs"))).unwrap();
        let declares_zz = src.lines().any(|l| {
            let l = l.trim_start();
            l.starts_with("fn zz_") || l.starts_with("async fn zz_")
        });
        if declares_zz && !no_cluster().contains(&stem) && stem != "gate_selection" {
            assert!(whole.contains(&stem), "{stem} declares a zz_ test (ordered teardown) but is not in gate/whole-file-retry.txt");
        }
    }
}

// ---------- the no-cluster section overlaps the cluster section ----------

#[test]
fn the_no_cluster_section_runs_concurrently_and_its_records_are_merged_whole() {
    let s = Shim::new();
    s.plan("harness_safety", &["slow"]);
    s.plan("turn", &["slow"]);
    let out = s.run(&[], &["--tier", "files", "harness_safety", "turn"]);
    let log = s.log();
    let pos = |needle: &str| log.find(needle).unwrap_or_else(|| panic!("{needle} missing: {log}"));
    assert!(pos("start harness_safety") < pos("end harness_safety") && pos("start turn") < pos("end harness_safety"), "sections did not overlap: {log}");
    assert!(pos("start harness_safety") < pos("end turn") && pos("start turn") < pos("end turn"), "{log}");
    let (dir, lines) = summary_of(&out);
    assert_eq!(lines.len(), 2, "{lines:?}");
    for l in &lines {
        assert!(l.split_whitespace().count() >= 9 && l.split_whitespace().nth(2).unwrap().starts_with("attempt="), "torn/interleaved record: {l:?}");
    }
    assert!(!Path::new(&dir).join("summary.nocluster.part").exists(), "the part file must be merged away");
    assert_eq!(out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&out.stdout).contains("files: ok=2 not_ok=0 selected=2"));
}

#[test]
fn the_no_cluster_section_never_reaps_the_cluster_files_forwards() {
    // Every cargo run plants a forward; the slow cluster file checks at its end that its own forward is still alive:
    // the nc file finishing (slowly or fast) mid-run must not kill the one planted for the running cluster file.
    let s = Shim::new();
    let rd = run_dir(&s);
    std::fs::write(s.dir.join("plant"), "").unwrap();
    s.plan("turn", &["slow"]);
    s.plan("harness_safety", &["pass"]);
    let out = s.run_with(&[], &["--tier", "files", "harness_safety", "turn"], &[("KUBECLAW_E2E_RUN_DIR", rd.to_str().unwrap()), ("SHIM_SLOW", "3")], None);
    assert_eq!(out.status.code(), Some(0));
    let log = s.log();
    assert!(log.contains("own-forward-alive turn"), "the no-cluster file's end killed the running cluster file's forward: {log}");
    let planted: Vec<u32> = std::fs::read_to_string(s.dir.join("planted")).unwrap().lines().map(|l| l.trim().parse().unwrap()).collect();
    assert_eq!(planted.len(), 2);
    for p in planted {
        assert!(wait_dead(p), "forward {p} was never reaped");
    }
}

#[test]
fn term_stops_both_sections_and_merges_what_the_background_section_recorded() {
    let s = Shim::new();
    s.plan("harness_safety", &["pass"]);
    s.plan("kube_context_pin", &["slow"]); // second no-cluster file: still running at TERM
    s.plan("turn", &["slow"]);
    let mut cmd = s.command(&[], &["--tier", "files", "kube_context_pin", "harness_safety", "turn"], &[("SHIM_SLOW", "30")], None, true);
    let mut child = cmd.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null()).spawn().unwrap();
    // wait until both slow files started
    for _ in 0..100 {
        let l = s.log();
        if l.contains("start turn") && l.contains("start kube_context_pin") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(s.log().contains("start turn") && s.log().contains("start kube_context_pin"), "{}", s.log());
    unsafe { libc_kill(child.id() as i32, 15) };
    let st = child.wait().unwrap();
    assert_eq!(st.code(), Some(143));
    let sleepers: Vec<u32> = std::fs::read_to_string(s.dir.join("sleepers")).unwrap().lines().map(|l| l.trim().parse().unwrap()).collect();
    assert_eq!(sleepers.len(), 2);
    for p in sleepers {
        assert!(wait_dead(p), "child {p} of a section survived TERM");
    }
    // the finished nc record survived the kill (merged), and no part file is left behind
    let outd = std::fs::read_dir(&s.dir).unwrap().flatten().map(|e| e.path()).find(|p| p.file_name().unwrap().to_string_lossy().starts_with("out-")).unwrap();
    let summary = std::fs::read_to_string(outd.join("summary.txt")).unwrap();
    assert!(summary.contains(" harness_safety "), "{summary}");
    assert!(!outd.join("summary.nocluster.part").exists());
}

extern "C" {
    #[link_name = "kill"]
    fn libc_kill(pid: i32, sig: i32) -> i32;
}

#[test]
fn a_leftover_part_file_is_merged_on_resume() {
    let s = Shim::new();
    let out_dir = s.dir.join("resume-dir");
    std::fs::create_dir_all(&out_dir).unwrap();
    std::fs::write(
        out_dir.join("summary.nocluster.part"),
        "ok harness_safety attempt=1 secs=1 passed=2 failed=0 ignored=0 load_start=0.1 load_end=0.1\n",
    )
    .unwrap();
    let out = s.run(&["--resume", out_dir.to_str().unwrap()], &["--tier", "files", "harness_safety"]);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stdout));
    assert!(String::from_utf8_lossy(&out.stdout).contains("skip harness_safety (ok, --resume)"));
    assert!(!out_dir.join("summary.nocluster.part").exists());
    assert_eq!(s.log().matches("cargo test --test harness_safety").count(), 0);
}

// ---------- several gates at once ----------

#[test]
fn two_gates_with_different_profiles_use_different_default_output_directories() {
    let s = Shim::new();
    let mut a = s.command(&[], &["--tier", "files", "turn"], &[("KUBECLAW_E2E_PROFILE", "shard-a")], None, false);
    let mut b = s.command(&[], &["--tier", "files", "turn"], &[("KUBECLAW_E2E_PROFILE", "shard-b")], None, false);
    let (ca, cb) = (a.stdout(std::process::Stdio::piped()).spawn().unwrap(), b.stdout(std::process::Stdio::piped()).spawn().unwrap());
    let (oa, ob) = (ca.wait_with_output().unwrap(), cb.wait_with_output().unwrap());
    assert_eq!(oa.status.code(), Some(0));
    assert_eq!(ob.status.code(), Some(0));
    let dir = |o: &Output| String::from_utf8_lossy(&o.stdout).lines().next().unwrap().to_string();
    assert_ne!(dir(&oa), dir(&ob));
    assert!(dir(&oa).contains("shard-a") && dir(&ob).contains("shard-b"), "{} {}", dir(&oa), dir(&ob));
}

#[test]
fn a_second_gate_on_the_same_output_directory_is_refused() {
    let s = Shim::new();
    s.plan("turn", &["slow"]);
    let od = s.dir.join("shared-out");
    let mut first = s.command(&["--out", od.to_str().unwrap()], &["--tier", "files", "turn"], &[("SHIM_SLOW", "5")], None, false);
    let mut c1 = first.stdout(std::process::Stdio::null()).spawn().unwrap();
    for _ in 0..100 {
        if s.log().contains("start turn") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let second = s.command(&["--out", od.to_str().unwrap()], &["--tier", "files", "harness_safety"], &[], None, false).output().unwrap();
    assert_eq!(second.status.code(), Some(2), "{}", String::from_utf8_lossy(&second.stderr));
    assert!(String::from_utf8_lossy(&second.stderr).contains("another gate is already using"));
    let _ = c1.wait();
}

// ---------- refresh-baseline.sh ----------

#[test]
fn refresh_baseline_rewrites_from_the_last_good_attempt_and_keeps_absent_stems() {
    let s = Shim::new();
    let base = s.dir.join("baseline.txt");
    std::fs::write(&base, "900.00 alpha 9\n700.00 beta 7\n500.00 gamma 5\n300.00 delta 3\n").unwrap();
    let summary = s.dir.join("summary.txt");
    std::fs::write(
        &summary,
        "\
ok alpha attempt=1 secs=100 passed=4 failed=0 ignored=1 load_start=1 load_end=1
REAL_FAIL beta attempt=1 secs=40 passed=1 failed=2 ignored=0 load_start=1 load_end=30
FLAKY_LOAD beta attempt=2 secs=60 passed=3 failed=0 ignored=0 load_start=1 load_end=1
OUTAGE gamma attempt=1 secs=50 passed=1 failed=1 ignored=0 load_start=1 load_end=1
OUTAGE gamma attempt=2 secs=30 passed=1 failed=1 ignored=0 load_start=1 load_end=1
ok newone attempt=1 secs=7 passed=2 failed=0 ignored=0 load_start=1 load_end=1
REAL_FAIL delta attempt=1 secs=9 passed=0 failed=1 ignored=0 load_start=1 load_end=1
torn epsilon attempt=1 secs=3
",
    )
    .unwrap();
    // partial retry: secs of the earlier attempts since the whole-file attempt are added back
    let mut text = std::fs::read_to_string(&summary).unwrap();
    text.push_str("OUTAGE part attempt=1 secs=50 passed=1 failed=2 ignored=1 load_start=1 load_end=1\n");
    text.push_str("ok part attempt=2 secs=10 passed=3 failed=0 ignored=1 load_start=1 load_end=1 retry=partial\n");
    std::fs::write(&summary, text).unwrap();
    let out = Command::new("bash")
        .arg(e2e_root().join("gate/refresh-baseline.sh"))
        .arg(&summary)
        .env("BASELINE_FILE", &base)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    let got = std::fs::read_to_string(&base).unwrap();
    assert_eq!(got, "500.00 gamma 5\n300.00 delta 3\n100.00 alpha 5\n60.00 beta 3\n60.00 part 4\n7.00 newone 2\n");
}

#[test]
fn ctrl_c_to_the_gate_group_leaves_no_survivor_and_the_directory_can_be_resumed() {
    use std::os::unix::process::CommandExt;
    let s = Shim::new();
    s.plan("turn", &["slow-ignore-int"]);
    s.plan("kube_context_pin", &["slow-ignore-int"]);
    let od = s.dir.join("ctrlc-out");
    let mut cmd = s.command(&["--out", od.to_str().unwrap()], &["--tier", "files", "turn", "kube_context_pin"], &[], None, false);
    // its own process group, so signalling -pgid is what a terminal's Ctrl-C does (the gate's jobs are in groups of their own)
    let mut child = cmd.process_group(0).stdout(std::process::Stdio::null()).spawn().unwrap();
    for _ in 0..100 {
        let l = s.log();
        if l.contains("start turn") && l.contains("start kube_context_pin") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(s.log().contains("start turn") && s.log().contains("start kube_context_pin"), "{}", s.log());
    unsafe { libc_kill(-(child.id() as i32), 2) };
    assert_eq!(child.wait().unwrap().code(), Some(130));
    let sleepers: Vec<u32> = std::fs::read_to_string(s.dir.join("sleepers")).unwrap().lines().map(|l| l.trim().parse().unwrap()).collect();
    assert_eq!(sleepers.len(), 2);
    for p in sleepers {
        assert!(wait_dead(p), "grandchild {p} that ignores INT and TERM survived");
    }
    // nothing holds the lock, so the same directory resumes
    let out = s.run(&["--resume", od.to_str().unwrap()], &["--tier", "files", "turn", "kube_context_pin"]);
    assert_eq!(out.status.code(), Some(0), "{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
}

#[test]
fn a_partial_rerun_with_the_wrong_count_leaves_an_explicit_record() {
    let s = Shim::new();
    std::fs::write(s.dir.join("exact-runs-none"), "").unwrap();
    s.plan("turn", &["fail-named-highload", "pass"]);
    let out = s.run(&[], &["--tier", "files", "turn"]);
    let (_, lines) = summary_of(&out);
    assert!(lines.iter().any(|l| l.contains("retry=partial-count-mismatch") && l.starts_with("REAL_FAIL turn ")), "{lines:?}");
}

/// docs/specs/2026-12-24-v2-long-running-tools.md section 11.3: each path of the feature selects the long-running-tools cluster file.
#[test]
fn the_long_running_tools_token_is_selected_by_its_paths() {
    for p in [
        "crates/coordinator/src/capability/mcp.rs",
        "crates/coordinator/src/turn/mod.rs",
        "crates/coordinator/src/turn/agent/run.rs",
        "crates/coordinator/src/gateway/mcp.rs",
        "crates/store/src/registry.rs",
        "crates/store/src/task.rs",
        "reference/capability-echo/src/main.rs",
        "e2e/manifests/capability-echo.yaml",
        "e2e/tests/long_running_tools.rs",
        "crates/store/src/agent_run.rs",
        "crates/store/src/capability.rs",
        "crates/coordinator/src/gateway/mod.rs",
        "crates/coordinator/src/server/wiring.rs",
        "crates/coordinator/src/turn/body.rs",
        "crates/coordinator/src/turn/control.rs",
        "crates/coordinator/src/task/agent.rs",
        "crates/coordinator/src/admin/registry_routes.rs",
        "crates/coordinator/src/admin/validation.rs",
        "crates/coordinator/src/admin/agent_routes.rs",
    ] {
        let s = parse(&gate(&["--tier", "affected", "HEAD"], Some(p)));
        assert!(s.cluster.iter().any(|c| c == "long_running_tools"), "{p} did not select long_running_tools: {:?}", s.cluster);
    }
    // the migration is a full stop
    let s = parse(&gate(&["--tier", "affected", "HEAD"], Some("crates/store/migrations/0124_capability_tool_timeouts.sql")));
    assert!(s.cluster.iter().any(|c| c == "long_running_tools"));
}

/// docs/specs/2026-12-24-v2-task-target-scope.md section 11.3: each path of the feature selects the target scope cluster file, and a broker
/// path keeps the broker-wide set it had.
#[test]
fn the_task_target_scope_token_is_selected_by_its_paths() {
    for p in [
        "crates/broker/src/decision/mod.rs",
        "crates/broker/src/token.rs",
        "crates/broker/src/catalog.rs",
        "conformance/egress/src/cases/scope.rs",
        "crates/coordinator/src/turn/mod.rs",
        "crates/coordinator/src/gateway/agent_runs_bg.rs",
        "crates/coordinator/src/jobs/k8s/mod.rs",
        "crates/coordinator/src/jobs/fake.rs",
        "crates/coordinator/src/task/agent.rs",
        "crates/store/src/task.rs",
        "crates/store/src/warm_sandbox.rs",
        "crates/coordinator/src/task/scope_policy_sweep.rs",
        "deploy/components/task-network-policies/rbac.yaml",
        "e2e/manifests/egress-profiles.yaml",
        "e2e/manifests/kustomization.yaml",
        "crates/proto/schemas/target_scope.json",
        "reference/capability-echo/src/main.rs",
        "e2e/manifests/capability-echo.yaml",
        "e2e/manifests/broker-catalog-patch.yaml",
        "e2e/tests/task_target_scope.rs",
    ] {
        let s = parse(&gate(&["--tier", "affected", "HEAD"], Some(p)));
        assert!(s.cluster.iter().any(|c| c == "task_target_scope"), "{p} did not select task_target_scope: {:?}", s.cluster);
    }
    // a broker file keeps the wide fallback set
    for p in ["crates/broker/src/token.rs", "crates/broker/src/decision/mod.rs", "crates/broker/src/catalog.rs"] {
        let s = parse(&gate(&["--tier", "affected", "HEAD"], Some(p)));
        assert!(s.cluster.iter().any(|c| c == "cred_positions"), "{p} lost the broker fallback set: {:?}", s.cluster);
    }
    // the component's manifests also select the install render check
    let s = parse(&gate(&["--tier", "affected", "HEAD"], Some("deploy/components/task-network-policies/rbac.yaml")));
    assert!(s.no_cluster.iter().any(|c| c == "install_render"), "{:?}", s.no_cluster);
    // the migration is a full stop
    let s = parse(&gate(&["--tier", "affected", "HEAD"], Some("crates/store/migrations/0125_task_target_scope.sql")));
    assert!(s.cluster.iter().any(|c| c == "task_target_scope"));
}

/// docs/specs/2026-12-24-v2-security-fixes.md section 11.3 and SF40: each path the security fixes touch selects their cluster file, the
/// sender migration is a full stop, and a store or coordinator path keeps the files it already selected.
#[test]
fn the_security_fixes_token_is_selected_by_its_paths() {
    for p in [
        "crates/coordinator/src/turn/hook_frame.rs",
        "crates/coordinator/src/channel/mod.rs",
        "crates/coordinator/src/auth/signed_webhook.rs",
        "crates/coordinator/src/admin/channel_instance_routes.rs",
        "crates/coordinator/src/capability/structured.rs",
        "crates/coordinator/src/gateway/mcp.rs",
        "crates/store/src/conversation.rs",
        "reference/capability-echo/src/main.rs",
        "reference/fake-llm/src/lib.rs",
        "e2e/tests/security_fixes.rs",
    ] {
        let s = parse(&gate(&["--tier", "affected", "HEAD"], Some(p)));
        assert!(s.cluster.iter().any(|c| c == "security_fixes"), "{p} did not select security_fixes: {:?}", s.cluster);
    }
    // the link code module selects the file and the device identity file that drives it
    let s = parse(&gate(&["--tier", "affected", "HEAD"], Some("crates/coordinator/src/identity_link.rs")));
    assert!(s.cluster.iter().any(|c| c == "security_fixes") && s.cluster.iter().any(|c| c == "identity"), "{:?}", s.cluster);
    // the sender migration is a full stop
    let s = parse(&gate(&["--tier", "affected", "HEAD"], Some("crates/store/migrations/0126_message_sender_principal.sql")));
    assert!(s.cluster.iter().any(|c| c == "security_fixes"), "{:?}", s.cluster);
    // a store path keeps the files it selected before
    let s = parse(&gate(&["--tier", "affected", "HEAD"], Some("crates/store/src/conversation.rs")));
    assert!(s.cluster.iter().any(|c| c == "registry"), "the store set was lost: {:?}", s.cluster);
}

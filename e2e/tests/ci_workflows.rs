//! Cluster-free checks of `.github/workflows/ci.yml`, `e2e.yml` and `images.yml` (docs/specs/2026-11-29-v2-ci-and-doc-tests.md C6).
//! No runner exists here, so this only pins what can be pinned: both files parse; every ci.yml job is one `scripts/ci.sh <job>`
//! line naming a job `scripts/ci.sh --list` accepts; the shard matrix agrees with the `/n` of the run line; every action is
//! pinned to a version tag (or rust-toolchain@stable with the pinned toolchain), kubectl to an explicit version; permissions
//! are read-only (except `packages: write` on the one job of images.yml that publishes); no file claims a hosted run; e2e.yml is
//! manual and marked unverified; images.yml builds the three core images and publishes only on a push.
//! Needs only bash (for `scripts/ci.sh --list`), no cargo build and no cluster.
use std::path::PathBuf;
use std::process::Command;

use serde_yaml::Value;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .canonicalize()
        .expect("repo root")
}

fn read(rel: &str) -> String {
    std::fs::read_to_string(repo_root().join(rel)).unwrap_or_else(|e| panic!("reading {rel}: {e}"))
}

fn parse(rel: &str) -> Value {
    serde_yaml::from_str(&read(rel)).unwrap_or_else(|e| panic!("{rel} is not valid YAML: {e}"))
}

fn ci_jobs_listed() -> Vec<String> {
    let out = Command::new("bash")
        .arg("scripts/ci.sh")
        .arg("--list")
        .current_dir(repo_root())
        .output()
        .expect("run scripts/ci.sh --list");
    assert!(
        out.status.success(),
        "scripts/ci.sh --list failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let jobs: Vec<String> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert!(!jobs.is_empty(), "scripts/ci.sh --list printed nothing");
    jobs
}

fn get<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    v.as_mapping()
        .and_then(|m| m.get(Value::String(key.to_string())))
}

fn jobs(doc: &Value) -> Vec<(String, &Value)> {
    get(doc, "jobs")
        .and_then(Value::as_mapping)
        .expect("a `jobs` mapping")
        .iter()
        .map(|(k, v)| (k.as_str().unwrap().to_string(), v))
        .collect()
}

fn steps(job: &Value) -> Vec<&Value> {
    get(job, "steps")
        .and_then(Value::as_sequence)
        .expect("steps")
        .iter()
        .collect()
}

/// `scripts/ci.sh <job> [arg]` -> (job, arg) for a step whose `run` starts with `scripts/ci.sh `.
fn ci_line(step: &Value) -> Option<(String, Option<String>)> {
    let run = get(step, "run")?.as_str()?.trim();
    let rest = run
        .strip_prefix("scripts/ci.sh ")?
        .replace("${{ matrix.shard }}", "${{matrix.shard}}");
    let mut it = rest.split_whitespace();
    let job = it.next()?.to_string();
    let arg = it
        .next()
        .map(|a| a.replace("${{matrix.shard}}", "${{ matrix.shard }}"));
    assert!(
        it.next().is_none(),
        "the run line has more than one argument: {run}"
    );
    Some((job, arg))
}

const WORKFLOWS: [&str; 3] = [
    ".github/workflows/ci.yml",
    ".github/workflows/e2e.yml",
    ".github/workflows/images.yml",
];

/// The one job allowed to write: images.yml's publisher, and only `packages`.
const IMAGES: &str = ".github/workflows/images.yml";
const IMAGES_JOB: &str = "core-images";

#[test]
fn both_workflow_files_parse_and_have_jobs() {
    for f in WORKFLOWS {
        let doc = parse(f);
        assert!(
            get(&doc, "name")
                .and_then(Value::as_str)
                .is_some_and(|n| !n.is_empty()),
            "{f}: a workflow name"
        );
        assert!(!jobs(&doc).is_empty(), "{f}: at least one job");
        for (name, job) in jobs(&doc) {
            assert!(
                get(job, "timeout-minutes")
                    .and_then(Value::as_u64)
                    .is_some_and(|m| m > 0),
                "{f}: job {name} needs timeout-minutes"
            );
        }
    }
}

#[test]
fn ci_triggers_are_push_to_main_and_pull_request() {
    let doc = parse(".github/workflows/ci.yml");
    let on = get(&doc, "on").expect("on");
    let branches: Vec<&str> = get(get(on, "push").expect("push trigger"), "branches")
        .and_then(Value::as_sequence)
        .expect("push branches")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(branches, ["main"]);
    assert!(get(on, "pull_request").is_some(), "a pull_request trigger");
    let conc = get(&doc, "concurrency").expect("concurrency");
    assert!(get(conc, "group")
        .and_then(Value::as_str)
        .is_some_and(|g| g.contains("github.ref")));
    let cancel = get(conc, "cancel-in-progress")
        .and_then(Value::as_str)
        .expect("cancel-in-progress is an expression");
    assert!(
        cancel.contains("refs/heads/main"),
        "main runs must not be cancelled: {cancel}"
    );
}

#[test]
fn every_ci_job_is_one_ci_sh_line_naming_a_listed_job() {
    let listed = ci_jobs_listed();
    let doc = parse(".github/workflows/ci.yml");
    let mut used = vec![];
    for (name, job) in jobs(&doc) {
        let lines: Vec<_> = steps(job).into_iter().filter_map(ci_line).collect();
        assert_eq!(
            lines.len(),
            1,
            "job {name}: exactly one step must run scripts/ci.sh, found {lines:?}"
        );
        let (ci_job, arg) = &lines[0];
        assert!(
            listed.contains(ci_job),
            "job {name}: `{ci_job}` is not in `scripts/ci.sh --list` ({listed:?})"
        );
        // no other step may run anything but an action or a plain setup command that is not a second ci.sh call
        for s in steps(job) {
            if let Some(run) = get(s, "run").and_then(Value::as_str) {
                assert!(
                    !run.contains("cargo "),
                    "job {name}: cargo is called by ci.sh, not by the workflow: {run}"
                );
            }
        }
        assert!(
            arg.is_some() == (ci_job == "test-coordinator-it"),
            "job {name}: unexpected argument {arg:?}"
        );
        used.push(ci_job.clone());
    }
    for j in &listed {
        assert!(
            used.contains(j),
            "`scripts/ci.sh --list` names {j} but no ci.yml job runs it"
        );
    }
}

#[test]
fn the_shard_matrix_is_one_to_n_and_matches_the_run_line() {
    let doc = parse(".github/workflows/ci.yml");
    let mut seen = false;
    for (name, job) in jobs(&doc) {
        let Some((ci_job, arg)) = steps(job).into_iter().find_map(ci_line) else {
            continue;
        };
        if ci_job != "test-coordinator-it" {
            continue;
        }
        seen = true;
        let arg = arg.expect("a shard argument");
        let (k, n) = arg
            .split_once('/')
            .unwrap_or_else(|| panic!("job {name}: argument {arg} is not <k>/<n>"));
        assert_eq!(k, "${{ matrix.shard }}", "job {name}");
        let n: u64 = n
            .parse()
            .unwrap_or_else(|_| panic!("job {name}: n in {arg}"));
        let shards: Vec<u64> = get(
            get(get(job, "strategy").expect("strategy"), "matrix").expect("matrix"),
            "shard",
        )
        .and_then(Value::as_sequence)
        .expect("matrix.shard list")
        .iter()
        .map(|v| v.as_u64().expect("integer shard"))
        .collect();
        assert_eq!(
            shards,
            (1..=n).collect::<Vec<_>>(),
            "job {name}: the matrix must be 1..={n}"
        );
        // the plan the script computes for n has exactly n non-empty shards
        let out = Command::new("bash")
            .args([
                "scripts/ci.sh",
                "test-coordinator-it",
                "--plan",
                &n.to_string(),
            ])
            .current_dir(repo_root())
            .output()
            .unwrap();
        assert!(out.status.success());
        let plan = String::from_utf8(out.stdout).unwrap();
        for s in 1..=n {
            assert!(
                plan.lines().any(|l| l.starts_with(&format!("{s}\t"))),
                "shard {s} of {n} is empty"
            );
        }
    }
    assert!(seen, "ci.yml has no test-coordinator-it job");
}

fn collect_uses(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::Mapping(m) => {
            for (k, val) in m {
                if k.as_str() == Some("uses") {
                    out.push(val.as_str().expect("uses is a string").to_string());
                } else {
                    collect_uses(val, out);
                }
            }
        }
        Value::Sequence(s) => s.iter().for_each(|x| collect_uses(x, out)),
        _ => {}
    }
}

fn toolchain_channel() -> String {
    read("rust-toolchain.toml")
        .lines()
        .find_map(|l| {
            l.trim().strip_prefix("channel").map(|r| {
                r.trim_start_matches([' ', '='])
                    .trim_matches('"')
                    .to_string()
            })
        })
        .expect("channel in rust-toolchain.toml")
}

/// A version tag: `v<major>` or `v<major>.<minor>.<patch>`, digits only.
fn is_version_tag(v: &str) -> bool {
    let Some(rest) = v.strip_prefix('v') else {
        return false;
    };
    let parts: Vec<&str> = rest.split('.').collect();
    (parts.len() == 1 || parts.len() == 3)
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

#[test]
fn the_version_tag_rule_accepts_and_refuses_what_it_should() {
    for ok in ["v4", "v2", "v0.0.19", "v1.31.4"] {
        assert!(is_version_tag(ok), "{ok}");
    }
    for bad in [
        "main",
        "master",
        "stable",
        "",
        "4",
        "v",
        "v4.1",
        "v4.x",
        "v1.2.3.4",
        "v1.2.3-rc1",
        "latest",
        "abc123",
    ] {
        assert!(!is_version_tag(bad), "{bad}");
    }
}

#[test]
fn every_action_is_pinned_to_a_version_tag() {
    let channel = toolchain_channel();
    for f in WORKFLOWS {
        let doc = parse(f);
        let mut all_uses = vec![];
        collect_uses(&doc, &mut all_uses);
        assert!(!all_uses.is_empty(), "{f}: no actions at all?");
        let mut step_uses = 0;
        for (name, job) in jobs(&doc) {
            for s in steps(job) {
                let Some(u) = get(s, "uses").and_then(Value::as_str) else {
                    continue;
                };
                step_uses += 1;
                let (action, ver) = u
                    .split_once('@')
                    .unwrap_or_else(|| panic!("{f}: job {name}: `uses: {u}` has no @version"));
                let with = |k: &str| {
                    get(s, "with")
                        .and_then(|w| get(w, k))
                        .and_then(Value::as_str)
                };
                if action == "dtolnay/rust-toolchain" && ver == "stable" {
                    // the branch name only selects the action's code; the toolchain itself must be the pinned one
                    assert_eq!(
                        with("toolchain"),
                        Some(channel.as_str()),
                        "{f}: job {name}: dtolnay/rust-toolchain@stable needs `with.toolchain` equal to rust-toolchain.toml's channel"
                    );
                } else {
                    assert!(
                        is_version_tag(ver),
                        "{f}: job {name}: `uses: {u}` must name a version tag v<major> or v<major>.<minor>.<patch>"
                    );
                }
                if action == "azure/setup-kubectl" {
                    let v = with("version").unwrap_or_else(|| {
                        panic!(
                            "{f}: job {name}: azure/setup-kubectl needs an explicit `with.version`"
                        )
                    });
                    assert!(
                        is_version_tag(v) && v.matches('.').count() == 2,
                        "{f}: job {name}: kubectl version {v:?} must be v<major>.<minor>.<patch>"
                    );
                }
            }
        }
        assert_eq!(
            step_uses,
            all_uses.len(),
            "{f}: a `uses:` outside a step (a reusable workflow?) is not checked: {all_uses:?}"
        );
    }
}

#[test]
fn permissions_are_read_only_and_runners_are_hosted_or_the_large_runner_variable() {
    for f in WORKFLOWS {
        let doc = parse(f);
        let perms = get(&doc, "permissions")
            .and_then(Value::as_mapping)
            .unwrap_or_else(|| panic!("{f}: workflow-level permissions"));
        assert_eq!(perms.len(), 1, "{f}: {perms:?}");
        assert_eq!(
            get(&doc, "permissions")
                .and_then(|p| get(p, "contents"))
                .and_then(Value::as_str),
            Some("read"),
            "{f}"
        );
        for (name, job) in jobs(&doc) {
            if let Some(p) = get(job, "permissions") {
                let writes: Vec<String> = p
                    .as_mapping()
                    .map(|m| {
                        m.iter()
                            .filter(|(_, v)| v.as_str() != Some("read"))
                            .map(|(k, v)| {
                                format!(
                                    "{}: {}",
                                    k.as_str().unwrap_or("?"),
                                    v.as_str().unwrap_or("?")
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let allowed: &[&str] = if f == IMAGES && name == IMAGES_JOB {
                    &["packages: write"]
                } else {
                    &[]
                };
                assert!(
                    writes.iter().all(|w| allowed.contains(&w.as_str())),
                    "{f}: job {name} widens permissions: {p:?}"
                );
            }
            let runs_on = get(job, "runs-on")
                .and_then(Value::as_str)
                .unwrap_or_else(|| panic!("{f}: job {name} runs-on"));
            let cond = get(job, "if").and_then(Value::as_str);
            if runs_on.contains("vars.CI_LARGE_RUNNER") {
                assert_eq!(cond, Some("vars.CI_LARGE_RUNNER != ''"), "{f}: job {name} on the large runner must be skipped while the variable is unset");
            } else {
                assert_eq!(runs_on, "ubuntu-latest", "{f}: job {name}");
                assert!(
                    cond.is_none_or(|c| !c.contains("CI_LARGE_RUNNER")),
                    "{f}: job {name}"
                );
            }
        }
    }
}

#[test]
fn no_workflow_claims_a_hosted_run_and_the_header_says_there_was_none() {
    for f in WORKFLOWS {
        let text = read(f).to_lowercase();
        for claim in [
            "verified on",
            "passes on",
            "passed on",
            "tested on a hosted",
            "known to work",
            "green on",
        ] {
            assert!(!text.contains(claim), "{f} contains the claim `{claim}`");
        }
    }
    // comment lines wrap, so compare the header with its `#` markers removed and whitespace collapsed
    let ci = read(".github/workflows/ci.yml")
        .lines()
        .map(|l| l.trim_start().trim_start_matches('#'))
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    let ci = ci.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        ci.contains("has not yet run on a hosted runner"),
        "ci.yml's header must say it has not yet run on a hosted runner"
    );
    assert!(
        ci.contains("not yet known whether every job fits a standard github-hosted runner"),
        "ci.yml's header must say runner availability is unknown"
    );
    assert!(
        ci.contains("scripts/ci.sh <job>"),
        "ci.yml's header must say how to reproduce a job locally"
    );
    assert!(
        ci.contains("ci_large_runner"),
        "ci.yml's header must explain the large-runner variable"
    );
}

#[test]
fn e2e_workflow_is_manual_only_and_marked_unverified() {
    let doc = parse(".github/workflows/e2e.yml");
    let on = get(&doc, "on")
        .and_then(Value::as_mapping)
        .expect("on is a mapping");
    let keys: Vec<&str> = on.keys().filter_map(Value::as_str).collect();
    assert_eq!(
        keys,
        ["workflow_dispatch"],
        "e2e.yml must be workflow_dispatch only"
    );
    let text = read(".github/workflows/e2e.yml");
    assert!(
        text.contains("UNVERIFIED"),
        "e2e.yml must carry the UNVERIFIED marker"
    );
    assert!(
        text.contains("gate-shards.sh"),
        "e2e.yml must say the four-cluster gate is a local procedure"
    );
}

#[test]
fn e2e_workflow_sizes_the_minikube_node_for_a_hosted_runner_and_lets_variables_override_it() {
    // e2e/harness-lib.sh defaults to 8192 MiB / 4 CPUs, which does not start on a small hosted runner.
    let doc = parse(".github/workflows/e2e.yml");
    let env = get(&doc, "env").expect("workflow-level env");
    for (var, default) in [("KUBECLAW_E2E_MEMORY", "6144"), ("KUBECLAW_E2E_CPUS", "2")] {
        let v = get(env, var)
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("e2e.yml env must set {var}"));
        assert_eq!(
            v,
            format!("${{{{ vars.{var} || '{default}' }}}}"),
            "e2e.yml: {var} must default to {default} and be overridable by the repository variable"
        );
    }
}

#[test]
fn the_test_jobs_build_with_two_jobs_and_the_others_with_the_ci_sh_default() {
    // The coordinator's test binaries link at 2.8-3.9 GB each; two at once fit a 7 GB runner, four would not. test-core's cold build
    // peaked at 5.3 GB of process memory with four jobs, too close to the same 7 GB.
    let doc = parse(".github/workflows/ci.yml");
    for (name, job) in jobs(&doc) {
        let v = get(job, "env").and_then(|e| get(e, "CARGO_BUILD_JOBS"));
        let n = v.map(|v| {
            v.as_u64().unwrap_or_else(|| {
                panic!("job {name}: CARGO_BUILD_JOBS must be an integer, got {v:?}")
            })
        });
        if name == "test-core" || name == "test-coordinator-lib" || name == "test-coordinator-it" {
            assert_eq!(n, Some(2), "job {name} must set CARGO_BUILD_JOBS: 2");
        } else {
            assert!(
                n.is_none_or(|n| n == 4),
                "job {name}: CARGO_BUILD_JOBS stays at scripts/ci.sh's default 4"
            );
        }
    }
    assert!(
        read("scripts/ci.sh").contains(r#"export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-4}""#),
        "scripts/ci.sh's default build jobs changed"
    );
}

#[test]
fn the_rust_cache_is_on_lint_docs_and_packaging_only_and_saved_from_main_only() {
    // Packaging is small (1.3 GB). Four ~4.3 GB shard caches plus the rest would exceed a 10 GB repository cache cap and evict each other.
    let doc = parse(".github/workflows/ci.yml");
    let mut cached = vec![];
    for (name, job) in jobs(&doc) {
        for s in steps(job) {
            if get(s, "uses")
                .and_then(Value::as_str)
                .is_some_and(|u| u.starts_with("Swatinem/rust-cache@"))
            {
                cached.push(name.clone());
                assert_eq!(
                    get(s, "with")
                        .and_then(|w| get(w, "save-if"))
                        .and_then(Value::as_str),
                    Some("${{ github.ref == 'refs/heads/main' }}"),
                    "job {name}: the cache is saved from main only"
                );
            }
        }
    }
    cached.sort();
    assert_eq!(
        cached,
        ["docs", "lint", "packaging"],
        "rust-cache belongs on lint, docs and packaging only"
    );
}

#[test]
fn the_installed_toolchain_is_the_one_rust_toolchain_toml_pins() {
    let channel = toolchain_channel();
    let doc = parse(".github/workflows/ci.yml");
    let mut installs = 0;
    for (name, job) in jobs(&doc) {
        for s in steps(job) {
            if get(s, "uses")
                .and_then(Value::as_str)
                .is_some_and(|u| u.starts_with("dtolnay/rust-toolchain@"))
            {
                installs += 1;
                let tc = get(s, "with")
                    .and_then(|w| get(w, "toolchain"))
                    .and_then(Value::as_str);
                assert_eq!(
                    tc,
                    Some(channel.as_str()),
                    "job {name}: toolchain must equal rust-toolchain.toml"
                );
            }
        }
    }
    assert!(installs > 0, "no job installs the toolchain");
}

#[test]
fn images_workflow_builds_the_three_core_targets_and_publishes_only_on_a_push() {
    let doc = parse(IMAGES);
    let on = get(&doc, "on").expect("images.yml: `on`");
    let push = get(on, "push").expect("images.yml: on.push");
    let seq = |v: Option<&Value>| -> Vec<String> {
        v.and_then(Value::as_sequence)
            .map(|s| {
                s.iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };
    assert_eq!(
        seq(get(push, "branches")),
        ["main"],
        "images.yml publishes from main only"
    );
    assert_eq!(
        seq(get(push, "tags")),
        ["v*.*.*"],
        "images.yml: version tags"
    );
    assert!(
        get(on, "pull_request").is_some(),
        "images.yml: pull requests build"
    );

    let all = jobs(&doc);
    assert_eq!(all.len(), 1, "images.yml: one job");
    let (name, job) = &all[0];
    assert_eq!(name, IMAGES_JOB);
    let mut targets = vec![];
    let mut gated = 0;
    for s in steps(job) {
        let uses = get(s, "uses").and_then(Value::as_str).unwrap_or("");
        let run = get(s, "run").and_then(Value::as_str).unwrap_or("");
        let with = |k: &str| get(s, "with").and_then(|w| get(w, k));
        if uses.starts_with("docker/build-push-action@") {
            assert_eq!(
                with("file").and_then(Value::as_str),
                Some("e2e/images.Dockerfile"),
                "the targets scripts/release.sh builds"
            );
            assert_ne!(
                with("push").and_then(Value::as_bool),
                Some(true),
                "a build step never pushes; the publish step does"
            );
            assert_eq!(
                with("load").and_then(Value::as_bool),
                Some(true),
                "built images are loaded for the smoke check"
            );
            assert_eq!(
                with("build-args").and_then(Value::as_str),
                Some("CARGO_BUILD_JOBS=4"),
                "every target caps the compiler jobs the same way (a different build argument would not share the builder stage)"
            );
            targets.push(
                with("target")
                    .and_then(Value::as_str)
                    .expect("a target")
                    .to_string(),
            );
        }
        let publishes =
            uses.starts_with("docker/login-action@") || run.contains("ci-images.sh publish");
        if publishes {
            gated += 1;
            assert_eq!(
                get(s, "if").and_then(Value::as_str),
                Some("github.event_name == 'push'"),
                "images.yml: a login or publish step runs only on a push: {s:?}"
            );
        }
    }
    targets.sort();
    assert_eq!(targets, ["broker", "coordinator", "operator"]);
    assert_eq!(gated, 2, "images.yml: one login step and one publish step");
    let script = read("scripts/ci-images.sh");
    assert!(
        script.contains("NAMES=(broker coordinator operator)"),
        "scripts/ci-images.sh publishes the same three"
    );
    let release = read("scripts/release.sh");
    assert!(
        release.contains("CORE_NAMES=(broker coordinator operator)"),
        "scripts/release.sh builds the same three"
    );
}

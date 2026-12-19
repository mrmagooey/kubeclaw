//! docs/INSTALL.md "Environment variable reference": the variable list is derived from the source, not hardcoded, so a
//! `KUBECLAW_*` variable added to the coordinator or the broker without a table row fails here.
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

const INSTALL: &str = include_str!("../../../docs/INSTALL.md");

/// Names that appear in the source but are not configuration the operator sets on that process: environment the
/// coordinator injects into tool Jobs and workloads (the tool author guide documents them).
const NOT_OPERATOR_CONFIG: &[&str] = &[
    "KUBECLAW_DELEGATION_TOKEN",
    "KUBECLAW_CHAT_BASE_URL",
    "KUBECLAW_GATEWAY_URL",
    "KUBECLAW_EMBEDDINGS_BASE_URL",
    "KUBECLAW_SERVICE_URL",
    "KUBECLAW_PROXY_TOKEN",
    "KUBECLAW_PROXY_HOSTPORT",
    // Permanently hidden test hooks (plan rulings 4 and 6): never documented for operators.
    "KUBECLAW_UNSTABLE_TEST_HOOKS",
    "KUBECLAW_UNSTABLE_RECOVERY_TICK_MS",
    "KUBECLAW_UNSTABLE_BINARY_VERSION",
    "KUBECLAW_COORDINATOR_SIGNAL_POLL_MS",
    // The Envoy acceptance/conformance tests' image override (broker envoy testkit): test-only, never operator config.
    "KUBECLAW_ENVOY_IMAGE",
    // The Envoy data plane (N3 task 7; spec 5.9). Operator-facing, but the INSTALL section "Operating the Envoy data plane"
    // lands in N4 with the deploy component: N4 REMOVES these four entries and adds their table rows in the same change.
    "KUBECLAW_BROKER_DATA_PLANE",
    "KUBECLAW_BROKER_AUTHZ_BIND",
    "KUBECLAW_BROKER_ROUTER_BIND",
    "KUBECLAW_BROKER_HEALTH_BIND",
];

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            rust_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

/// Net brace depth change of one line of Rust, ignoring braces inside string/char literals and `//` comments. Good
/// enough to find the end of a test module; raw strings holding unbalanced braces would defeat it, and the scanner
/// sanity checks below would then notice the missing variables.
fn brace_delta(line: &str) -> i32 {
    let (mut d, mut in_str) = (0, false);
    let cs: Vec<char> = line.chars().collect();
    let mut i = 0;
    while i < cs.len() {
        let c = cs[i];
        match c {
            '\\' if in_str => i += 1,
            '"' => in_str = !in_str,
            '/' if !in_str && cs.get(i + 1) == Some(&'/') => break,
            '\'' if !in_str && cs.get(i + 2) == Some(&'\'') => i += 2,
            '{' if !in_str => d += 1,
            '}' if !in_str => d -= 1,
            _ => {}
        }
        i += 1;
    }
    d
}

/// `mod x`, `pub mod x` or any `pub(...) mod x` (the line is already trimmed).
fn is_mod_line(l: &str) -> bool {
    l.starts_with("mod ") || l.starts_with("pub mod ") || (l.starts_with("pub(") && l.contains(" mod "))
}

/// Every `KUBECLAW_[A-Z0-9_]*` token in `src` outside `#[cfg(test)] mod ... { }` blocks and comment lines. A
/// `#[cfg(test)]` on anything else (a helper fn, an import) hides nothing. A token ending in `_` is a prefix of a
/// formatted name (`KUBECLAW_SERVICE_{}_URL`), not a variable.
fn vars_in(src: &str) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let lines: Vec<&str> = src.lines().collect();
    let (mut i, mut skip_depth) = (0, None::<i32>);
    while i < lines.len() {
        let line = lines[i];
        i += 1;
        if let Some(depth) = skip_depth.as_mut() {
            *depth += brace_delta(line);
            if *depth <= 0 {
                skip_depth = None;
            }
            continue;
        }
        let t = line.trim_start();
        if t.starts_with("#[cfg(test)]") {
            let next = lines[i..]
                .iter()
                .map(|l| l.trim_start())
                .find(|l| !l.starts_with("#[") && !l.starts_with("//"));
            if next.is_some_and(is_mod_line) {
                // the `mod x {` line itself opens the block: fold it into the depth below
                let mod_line = lines[i..]
                    .iter()
                    .position(|l| {
                        let l = l.trim_start();
                        is_mod_line(l)
                    })
                    .unwrap();
                i += mod_line;
                let d = brace_delta(lines[i]);
                i += 1;
                skip_depth = if d > 0 { Some(d) } else { None };
            }
            continue;
        }
        if t.starts_with("//") {
            continue;
        }
        let mut rest = line;
        while let Some(i) = rest.find("KUBECLAW_") {
            let tail = &rest[i..];
            let end = tail
                .find(|c: char| !(c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'))
                .unwrap_or(tail.len());
            let tok = &tail[..end];
            if !tok.ends_with('_') && !NOT_OPERATOR_CONFIG.contains(&tok) {
                found.insert(tok.to_string());
            }
            rest = &tail[end..];
        }
    }
    found
}

fn vars_under(dir: &str, skip_file: Option<&str>) -> BTreeSet<String> {
    let mut files = Vec::new();
    rust_files(&repo_root().join(dir), &mut files);
    assert!(!files.is_empty(), "no sources under {dir}");
    files
        .iter()
        .filter(|f| skip_file.is_none_or(|s| f.file_name().unwrap() != s))
        .flat_map(|f| vars_in(&std::fs::read_to_string(f).unwrap()))
        .collect()
}

/// The text of the `### <heading>` subsection of the reference section.
fn table(heading: &str) -> &'static str {
    let start = INSTALL
        .find("## Environment variable reference")
        .expect("INSTALL has the Environment variable reference section");
    let end = start
        + INSTALL[start + 3..]
            .find("\n## ")
            .expect("a section follows the reference")
        + 3;
    let section = &INSTALL[start..end];
    let h = format!("### {heading}\n");
    let from = section
        .find(&h)
        .unwrap_or_else(|| panic!("the reference has a '{heading}' subsection"));
    let body = &section[from + h.len()..];
    &body[..body.find("\n### ").unwrap_or(body.len())]
}

fn assert_documented(vars: BTreeSet<String>, heading: &str) {
    let t = table(heading);
    let missing: Vec<_> = vars
        .iter()
        .filter(|v| !t.contains(&format!("| `{v}` |")))
        .collect();
    assert!(
        missing.is_empty(),
        "docs/INSTALL.md '### {heading}' has no table row for: {missing:?}"
    );
}

#[test]
fn every_coordinator_variable_has_a_row() {
    // kubeclaw-admin is a separate operator CLI with its own table.
    let vars = vars_under("crates/coordinator/src", Some("kubeclaw-admin.rs"));
    // Guards the scanner itself: if it silently found nothing the test would pass vacuously.
    for known in [
        "KUBECLAW_DATABASE_URL",
        "KUBECLAW_JOB_RUNNER",
        "KUBECLAW_GATEWAY_CHAT_UPSTREAM",
        "KUBECLAW_BACKGROUND_JOBS_MAX",
        "KUBECLAW_CAPABILITY_CA_BUNDLE",
    ] {
        assert!(vars.contains(known), "scanner missed {known}");
    }
    assert_documented(vars, "Coordinator");
}

#[test]
fn every_broker_variable_has_a_row() {
    let vars = vars_under("crates/broker/src", None);
    for known in [
        "KUBECLAW_CATALOG_PATH",
        "KUBECLAW_INTERNAL_RANGES",
        "KUBECLAW_VAULT_ADDR",
    ] {
        assert!(vars.contains(known), "scanner missed {known}");
    }
    assert_documented(vars, "Broker");
}

#[test]
fn every_admin_cli_variable_has_a_row() {
    let src =
        std::fs::read_to_string(repo_root().join("crates/coordinator/src/bin/kubeclaw-admin.rs"))
            .unwrap();
    // The variables kubeclaw-admin itself reads (clap `env =`); every other name in the file is a message about the
    // coordinator. Each must still appear in the source, so a removed or renamed read fails here.
    let own: BTreeSet<String> = [
        "KUBECLAW_ADMIN_URL",
        "KUBECLAW_ADMIN_TOKEN",
        "KUBECLAW_ADMIN_API_KEY",
        "KUBECLAW_ADMIN_CA_FILE",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    for v in &own {
        assert!(
            src.contains(&format!("env = \"{v}\"")),
            "kubeclaw-admin no longer reads {v} via clap env"
        );
    }
    // Distinct names, not occurrences: `users` re-declares the credential flags so they can follow its subcommands.
    let read: BTreeSet<&str> = src
        .match_indices("env = \"KUBECLAW_")
        .map(|(i, m)| {
            let rest = &src[i + m.len() - "KUBECLAW_".len()..];
            &rest[..rest.find('"').unwrap()]
        })
        .collect();
    assert!(
        read.len() == own.len(),
        "kubeclaw-admin reads another KUBECLAW_* env var: add it to this list and the Operator CLI table"
    );
    assert_documented(own, "Operator CLI");
}

#[test]
fn the_outside_kubernetes_recipe_uses_the_variables_it_needs() {
    let start = INSTALL
        .find("## Running outside Kubernetes")
        .expect("INSTALL has a Running outside Kubernetes section");
    let section = &INSTALL[start..];
    for needle in [
        "KUBECLAW_JOB_RUNNER=none",
        "kubeclaw-store seed",
        "--if-missing",
        "init-keyring",
        "fake-llm",
        "KUBECLAW_BROKER_ANTHROPIC_BASE_URL=http://127.0.0.1:8080/anthropic",
        "-p 127.0.0.1:5432:5432",
        "kubeclaw-channel-http",
        "does **not** work",
        "not permitted: this identity has no access",
        r#""type": "http""#,
        "Tools.",
        "Workload identity.",
    ] {
        assert!(section.contains(needle), "recipe lacks {needle:?}");
    }
}

/// docs/INSTALL.md "Metrics": every family either process renders is named in the document. The names come from the rendered
/// `# TYPE` lines, so a family added without a row fails here; the pool and queue gauges render only once the binary registers
/// their sources, so they are listed explicitly.
#[test]
fn every_rendered_metric_family_is_documented() {
    const CONDITIONAL: &[&str] = &[
        "kubeclaw_db_pool_max_connections",
        "kubeclaw_db_pool_connections",
        "kubeclaw_db_pool_idle_connections",
        "kubeclaw_db_pool_in_use_connections",
        "kubeclaw_turn_queue_depth",
        "kubeclaw_turns_in_flight",
    ];
    let rendered = [
        kubeclaw_coordinator::metrics::render_all(),
        kubeclaw_broker::metrics::render_all(),
    ];
    let mut names: BTreeSet<String> = rendered
        .iter()
        .flat_map(|t| t.lines())
        .filter_map(|l| l.strip_prefix("# TYPE "))
        .filter_map(|l| l.split_whitespace().next())
        .map(str::to_string)
        .collect();
    names.extend(CONDITIONAL.iter().map(|s| s.to_string()));
    assert!(names.len() > 30, "too few families parsed: {names:?}");
    let missing: Vec<&String> = names
        .iter()
        .filter(|n| !INSTALL.contains(&format!("`{n}")))
        .collect();
    assert!(missing.is_empty(), "families missing from docs/INSTALL.md: {missing:?}");
}

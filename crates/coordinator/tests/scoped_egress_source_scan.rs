//! Source scan for the operator's network ranges (the deny list and the allow-list): the one place that decides is `scope_policy`, and
//! every caller of `build` hands it the allow-list and handles both refusals.
use std::path::{Path, PathBuf};

fn src_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            rust_files(&p, out);
        } else if p.extension().is_some_and(|e| e == "rs") {
            out.push(p);
        }
    }
}

/// The non-test part of a source file: nothing from the first `#[cfg(test)]` on, and nothing at all for a `*_tests.rs` file.
fn production(path: &Path, src: &str) -> String {
    let name = path.file_name().unwrap().to_string_lossy();
    if name.ends_with("_tests.rs") {
        return String::new();
    }
    match src.find("#[cfg(test)]") {
        Some(i) => src[..i].to_string(),
        None => src.to_string(),
    }
}

fn production_sources() -> Vec<(String, String)> {
    let mut files = Vec::new();
    rust_files(&src_root(), &mut files);
    files
        .into_iter()
        .map(|f| {
            let src = std::fs::read_to_string(&f).unwrap();
            let name = f.strip_prefix(src_root()).unwrap().display().to_string();
            (name, production(&f, &src))
        })
        .collect()
}

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The argument lists (text between the parentheses) of every call `name(` that is not a definition (`fn name(`) and not part of a
/// longer identifier.
fn calls<'a>(src: &'a str, name: &str) -> Vec<&'a str> {
    let needle = format!("{name}(");
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(i) = src[from..].find(&needle) {
        let at = from + i;
        let open = at + needle.len();
        from = open;
        let before = &src[..at];
        if before.chars().next_back().is_some_and(is_ident) || before.ends_with("fn ") {
            continue;
        }
        let mut depth = 1usize;
        let mut end = open;
        for (k, c) in src[open..].char_indices() {
            match c {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        end = open + k;
                        break;
                    }
                }
                _ => {}
            }
        }
        out.push(&src[open..end]);
    }
    out
}

/// The top-level arguments of an argument list.
fn split_args(args: &str) -> Vec<&str> {
    let (mut depth, mut start) = (0i32, 0usize);
    let mut out = Vec::new();
    for (i, c) in args.char_indices() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            ',' if depth == 0 => {
                out.push(&args[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    let last = &args[start..];
    if !last.trim().is_empty() {
        out.push(last);
    }
    out
}

/// A violation message for each production call of the scope policy builder that does not pass five arguments, the fourth naming `allow`.
fn build_calls_without_allow(file: &str, src: &str) -> Vec<String> {
    if !(src.contains("scope_policy::build(")
        || src.contains("scope_policy::{") && src.contains("build"))
    {
        return Vec::new();
    }
    calls(src, "build")
        .into_iter()
        .filter(|args| {
            let parts = split_args(args);
            parts.len() != 5 || !parts[3].contains("allow")
        })
        .map(|args| format!("{file}: build({}) passes no allow-list", args.trim()))
        .collect()
}

#[test]
fn every_build_call_passes_the_allow_list() {
    let mut found = 0;
    for (name, src) in production_sources() {
        if name.ends_with("scope_policy.rs") {
            continue;
        }
        let v = build_calls_without_allow(&name, &src);
        assert!(v.is_empty(), "{v:?}");
        if src.contains("scope_policy::build(")
            || src.contains("scope_policy::{") && src.contains("build")
        {
            found += calls(&src, "build").len();
        }
    }
    assert_eq!(found, 3, "egress_for_scope and the two sweep sites");
}

#[test]
fn the_build_scan_has_a_positive_control() {
    let bad = "use crate::jobs::k8s::scope_policy::build;\nfn f() { let s = scope_policy::build(root, &scope, deny, dns); }";
    assert_eq!(build_calls_without_allow("x.rs", bad).len(), 1);
    let no_allow_name = "fn f() { scope_policy::build(root, &scope, deny, other, dns); }";
    assert_eq!(build_calls_without_allow("x.rs", no_allow_name).len(), 1);
    let good =
        "fn f() { scope_policy::build(*root, scope, &self.deny, &self.allow, dns_cluster); }";
    assert!(build_calls_without_allow("x.rs", good).is_empty());
    let nested = "fn f() { scope_policy::build(root, &scope(a, b), deny, allow, dns); }";
    assert!(build_calls_without_allow("x.rs", nested).is_empty());
}

/// Production callers of `check_targets` outside its own module.
fn check_targets_callers(sources: &[(String, String)]) -> Vec<String> {
    sources
        .iter()
        .flat_map(|(name, src)| {
            calls(src, "check_targets")
                .into_iter()
                .map(move |_| name.clone())
        })
        .collect()
}

#[test]
fn check_targets_is_called_only_by_check_ranges() {
    let sources = production_sources();
    assert_eq!(
        check_targets_callers(&sources),
        vec!["jobs/k8s/scope_policy.rs".to_string()]
    );
    let (_, policy) = sources
        .iter()
        .find(|(n, _)| n == "jobs/k8s/scope_policy.rs")
        .unwrap();
    let at = policy
        .find(
            "
    check_targets(",
        )
        .unwrap();
    let ranges = policy.find("pub fn check_ranges(").unwrap();
    assert!(
        at > ranges && !policy[ranges..at].contains("\npub fn "),
        "the one call is inside check_ranges"
    );
    // Positive control: a caller elsewhere is found.
    let extra = vec![(
        "gateway/x.rs".to_string(),
        "fn f() { check_targets(scope, deny) }".to_string(),
    )];
    assert_eq!(
        check_targets_callers(&extra),
        vec!["gateway/x.rs".to_string()]
    );
}

/// Lines within three of a `TargetRefused::` mention that hold a wildcard arm.
fn wildcard_near_refused(src: &str) -> Vec<String> {
    let lines: Vec<&str> = src.lines().collect();
    let mut out = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        if !l.contains("TargetRefused::") {
            continue;
        }
        let lo = i.saturating_sub(3);
        let hi = (i + 4).min(lines.len());
        for w in &lines[lo..hi] {
            if w.trim_start().starts_with("_ =>") || w.trim_start().starts_with("_ if ") {
                out.push(w.trim().to_string());
            }
        }
    }
    out
}

fn handles_both_variants(src: &str) -> bool {
    src.contains("TargetRefused::Denied") && src.contains("TargetRefused::NotAllowed")
}

#[test]
fn target_refused_is_matched_without_a_wildcard() {
    let sources = production_sources();
    for file in [
        "jobs/k8s/egress.rs",
        "task/scope_policy_sweep.rs",
        "gateway/agent_runs.rs",
    ] {
        let (_, src) = sources.iter().find(|(n, _)| n == file).unwrap();
        assert!(handles_both_variants(src), "{file} names both variants");
        assert!(wildcard_near_refused(src).is_empty(), "{file}");
    }
    // Positive controls.
    let wild = "match r {\n    TargetRefused::Denied(_) => 1,\n    _ => 2,\n}";
    assert_eq!(wildcard_near_refused(wild).len(), 1);
    assert!(!handles_both_variants(wild));
}

/// The text of every `EffectiveRules { ... }` construction (not the definition, not a destructuring `let`).
fn effective_rules_constructions(src: &str) -> Vec<&str> {
    let needle = "EffectiveRules {";
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(i) = src[from..].find(needle) {
        let at = from + i;
        from = at + needle.len();
        let line_start = src[..at].rfind('\n').map_or(0, |n| n + 1);
        let prefix = src[line_start..at].trim_start();
        if prefix.starts_with("pub struct")
            || prefix.ends_with("let ")
            || prefix.starts_with("///")
            || prefix.starts_with("//")
        {
            continue;
        }
        let end = src[from..].find('}').map_or(src.len(), |e| from + e);
        out.push(&src[at..end]);
    }
    out
}

#[test]
fn every_effective_rules_construction_states_the_scope_flag() {
    let sources = production_sources();
    let mut seen = 0;
    for (name, src) in &sources {
        for construction in effective_rules_constructions(src) {
            seen += 1;
            assert!(construction.contains("scoped"), "{name}: {construction}");
        }
    }
    assert!(seen >= 6, "the six call sites were found: {seen}");
    // Positive controls.
    assert_eq!(
        effective_rules_constructions("x(EffectiveRules { nest, ..EffectiveRules::default() })")
            .len(),
        1
    );
    assert!(!effective_rules_constructions(
        "x(EffectiveRules { nest, ..EffectiveRules::default() })"
    )[0]
    .contains("scoped"));
    assert!(
        effective_rules_constructions("let EffectiveRules { nest, scoped } = rules;").is_empty()
    );
}

#[test]
fn the_capability_rule_of_effective_tools_reads_the_flag() {
    let sources = production_sources();
    let (_, src) = sources
        .iter()
        .find(|(n, _)| n == "turn/agent/mod.rs")
        .unwrap();
    let start = src.find("pub fn effective_tools(").unwrap();
    let body = &src[start..src[start..].find("\n}\n").map_or(src.len(), |e| start + e)];
    assert!(body.contains("if scoped && capability.is_some() && !profile.tools.iter().any(|item| item == &t.name)"), "{body}");
    // The flag is never stored or taken from the gate.
    assert!(!src.contains("scoped: deps.turn_control.task_network_policies"));
    // Positive control: a body without the flag fails the same test.
    assert!(
        !"fn f() { profile.tools.iter().any(|item| item_matches(item, name, cap)) }"
            .contains("scoped &&")
    );
}

#[test]
fn add_task_scoped_passes_the_computed_flag() {
    let sources = production_sources();
    let (_, src) = sources
        .iter()
        .find(|(n, _)| n == "turn/agent/mod.rs")
        .unwrap();
    let start = src.find("async fn add_task_scoped(").unwrap();
    let body = &src[start..src[start..].find("\n}\n").map_or(src.len(), |e| start + e)];
    assert!(
        body.contains("EffectiveRules { approval_reachable, scoped,"),
        "{body}"
    );
    assert!(
        !body.contains("scoped: false") && !body.contains("scoped: true"),
        "{body}"
    );
    // The caller hands it the computed value.
    assert!(src.contains("add_task_scoped(deps, ctx, &profile, (approval_reachable, scoped),"));
    // Positive control.
    assert!(!"EffectiveRules { approval_reachable, scoped: false, ..d }"
        .contains("EffectiveRules { approval_reachable, scoped,"));
}

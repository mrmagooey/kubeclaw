//! The mint choke point of the task target scope (docs/specs/2026-12-24-v2-task-target-scope.md TS10, 6.3): every production `KeyRing`
//! mint outside the broker crate is a row of the spec's inventory table, so a new mint site fails here until it is classified and
//! passes a `ScopeClaim` on purpose. Production code only: everything from the file's inline `#[cfg(test)] mod` on is ignored, and
//! comments and string literals are blanked before the call scan.
use std::path::{Path, PathBuf};

/// `(file under src/, enclosing fn, method)`, one row per production call. 21 sites of spec 6.3; site 13 is the `mint_tunnel` call
/// that takes no claim. A 22nd, the file retrieval token (`mint_export_read`), takes no target scope either: it reads exports only.
const SITES: &[(&str, &str, &str)] = &[
    (
        "jobs/k8s/foreground.rs",
        "attempt_with",
        "mint_job_with_services",
    ),
    (
        "jobs/k8s/background.rs",
        "start_bg",
        "mint_job_with_services",
    ),
    (
        "turn/mod.rs",
        "capability_user_credentials_coded",
        "mint_user_credentials",
    ),
    ("turn/delegation.rs", "turn_delegation", "mint_delegation"),
    (
        "turn/delegation.rs",
        "job_task_delegation",
        "mint_delegation",
    ),
    ("gateway/mcp.rs", "mint_child", "mint_delegation"),
    (
        "turn/delegation.rs",
        "service_delegation",
        "mint_delegation",
    ),
    ("gateway/tasks.rs", "delegation_run", "mint_delegation"),
    ("gateway/export_token.rs", "mint", "mint_export_read"),
    (
        "gateway/exchange.rs",
        "mint_broker_token",
        "mint_with_services_until",
    ),
    ("gateway/exchange.rs", "run", "mint_delegation"),
    ("admin/service_token_routes.rs", "mint", "mint_delegation"),
    (
        "admin/channel_token_routes.rs",
        "mint_for_entries",
        "mint_until",
    ),
    (
        "admin/channel_token_routes.rs",
        "mint_for_entries",
        "mint_tunnel_until",
    ),
    ("capability/mcp.rs", "authorize", "mint"),
    ("auth/signed_webhook.rs", "verify", "mint"),
    ("auth/matrix.rs", "verify", "mint"),
    ("llm/upstream.rs", "forward", "mint"),
    ("llm/openai_chat.rs", "mint_token", "mint"),
    ("llm/audio.rs", "mint_token", "mint"),
    ("llm/anthropic.rs", "mint_token", "mint"),
    (
        "bin/kubeclaw-coordinator.rs",
        "run_mint_workload_token",
        "mint",
    ),
];

const METHODS: &[&str] = &[
    "mint",
    "mint_until",
    "mint_job_with_services",
    "mint_with_services_until",
    "mint_user_credentials",
    "mint_tunnel",
    "mint_tunnel_until",
    "mint_delegation",
    "mint_export_read",
];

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

/// The length of the char literal at the start of `b` (`'x'`, `'\x'`, `'\u{..}'`, `'"'`), or `None` when it is a lifetime or a label
/// (`'a`, `'static`, `'outer:`), which has no closing quote right after one character.
fn char_literal_len(b: &[char]) -> Option<usize> {
    if b.first() != Some(&'\'') {
        return None;
    }
    if b.get(1) == Some(&'\\') {
        let close = b.iter().skip(3).position(|&c| c == '\'')?;
        // An escape is short (`'\n'`, `'\x7f'`, `'\u{10ffff}'`); a longer gap is no char literal.
        return (close + 4 <= 12).then_some(close + 4);
    }
    (b.get(2) == Some(&'\'') && b.get(1) != Some(&'\'')).then_some(3)
}

/// `src` with comments and string or char literals blanked (newlines kept).
fn strip(src: &str) -> String {
    let b: Vec<char> = src.chars().collect();
    let mut out = String::with_capacity(src.len());
    let blank = |c: char| if c == '\n' { '\n' } else { ' ' };
    let mut i = 0;
    while i < b.len() {
        let (c, next) = (b[i], b.get(i + 1).copied());
        if c == '/' && next == Some('/') {
            while i < b.len() && b[i] != '\n' {
                out.push(' ');
                i += 1;
            }
        } else if c == '/' && next == Some('*') {
            let mut depth = 0;
            while i < b.len() {
                if b[i] == '/' && b.get(i + 1) == Some(&'*') {
                    depth += 1;
                    out.push_str("  ");
                    i += 2;
                } else if b[i] == '*' && b.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    out.push_str("  ");
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    out.push(blank(b[i]));
                    i += 1;
                }
            }
        } else if let Some(len) = char_literal_len(&b[i..]) {
            for &ch in &b[i..i + len] {
                out.push(blank(ch));
            }
            i += len;
        } else if c == '"' {
            out.push(' ');
            i += 1;
            while i < b.len() && b[i] != '"' {
                if b[i] == '\\' {
                    out.push(' ');
                    i += 1;
                }
                if i < b.len() {
                    out.push(blank(b[i]));
                    i += 1;
                }
            }
            out.push(' ');
            i += 1;
        } else {
            out.push(c);
            i += 1;
        }
    }
    out
}

/// `stripped` (the output of `strip`) with every inline `#[cfg(test)] mod name { .. }` block blanked (newlines kept, so line numbers
/// hold). Production code after an early test module stays visible; a `#[cfg(test)]` on a declaration or an item is production-side
/// and is left alone.
fn without_test_modules(stripped: &str) -> String {
    let mut b: Vec<char> = stripped.chars().collect();
    let mut from = 0;
    let marker: Vec<char> = "#[cfg(test)]".chars().collect();
    while let Some(at) =
        (from..b.len().saturating_sub(marker.len())).find(|&i| b[i..i + marker.len()] == marker[..])
    {
        let after: String = b[at + marker.len()..].iter().collect();
        let rest = after.trim_start();
        let skipped = after.len() - rest.len();
        let opens = rest
            .find(['{', ';'])
            .filter(|&e| rest.as_bytes()[e] == b'{')
            .filter(|&e| {
                let head = rest[..e].trim();
                let head = head.strip_prefix("pub").map_or(head, |h| {
                    let h = h.trim_start();
                    h.strip_prefix('(')
                        .and_then(|p| p.split_once(')'))
                        .map_or(h, |(_, t)| t)
                        .trim_start()
                });
                head.strip_prefix("mod ").is_some_and(|n| {
                    !n.trim().is_empty()
                        && n.trim().chars().all(|c| c.is_alphanumeric() || c == '_')
                })
            });
        let Some(brace_off) = opens else {
            from = at + 1;
            continue;
        };
        // `after` is ASCII-blanked code, so char and byte offsets agree up to the brace.
        let open = at + marker.len() + skipped + brace_off;
        let mut depth = 0;
        let mut end = open;
        for (i, c) in b.iter().enumerate().skip(open) {
            match c {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        end = i;
                        break;
                    }
                }
                _ => {}
            }
        }
        for c in &mut b[at..=end] {
            if *c != '\n' {
                *c = ' ';
            }
        }
        from = end + 1;
    }
    b.into_iter().collect()
}

/// The name of the last `fn` declared before `at` in the stripped text.
fn enclosing_fn(text: &str, at: usize) -> String {
    let before = &text[..at];
    let mut best = String::new();
    let mut from = 0;
    while let Some(p) = before[from..].find("fn ") {
        let s = from + p;
        let boundary = s == 0
            || !before.as_bytes()[s - 1].is_ascii_alphanumeric()
                && before.as_bytes()[s - 1] != b'_';
        if boundary {
            best = before[s + 3..]
                .trim_start()
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
        }
        from = s + 3;
    }
    best
}

/// Every production mint call as `(file, enclosing fn, method)`, with repeats.
fn found_sites() -> Vec<(String, String, String)> {
    let root = src_root();
    let mut files = Vec::new();
    rust_files(&root, &mut files);
    let mut found = Vec::new();
    for f in files {
        let rel = f
            .strip_prefix(&root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let src = std::fs::read_to_string(&f).unwrap();
        let text = without_test_modules(&strip(&src));
        for m in METHODS {
            let needle = format!(".{m}(");
            let mut from = 0;
            while let Some(at) = text[from..].find(&needle) {
                let pos = from + at;
                found.push((rel.clone(), enclosing_fn(&text, pos), m.to_string()));
                from = pos + needle.len();
            }
        }
    }
    found.sort();
    found
}

#[test]
fn mint_inventory_is_pinned() {
    let found = found_sites();
    let mut want: Vec<_> = SITES
        .iter()
        .map(|(f, n, m)| (f.to_string(), n.to_string(), m.to_string()))
        .collect();
    want.sort();
    assert_eq!(
        found, want,
        "a production mint site changed: classify it in section 6.3 of docs/specs/2026-12-24-v2-task-target-scope.md and in SITES here, \
         and pass its ScopeClaim on purpose"
    );
}

#[test]
fn the_scan_sees_production_sites_after_an_early_cfg_test_item() {
    // A `#[cfg(test)]` on a declaration is production-side: only an inline `#[cfg(test)] mod x {` ends the production text.
    let src = "#[cfg(test)]\nuse a::b;\n#[cfg(test)]\nmod early {\n fn t() { k.mint(b); }\n}\nfn prod() { k.mint(a); }\n";
    let text = without_test_modules(&strip(src));
    assert_eq!(text.matches(".mint(").count(), 1, "{text}");
    assert_eq!(enclosing_fn(&text, text.find(".mint(").unwrap()), "prod");
}

#[test]
fn tool_invocation_deserialises_unscoped() {
    use kubeclaw_broker::ScopeClaim;
    use kubeclaw_coordinator::jobs::ToolInvocation;
    let inv: ToolInvocation = serde_json::from_value(serde_json::json!({
        "tool": "t", "arguments": {}, "turn_id": "x", "workspace": "w"
    }))
    .unwrap();
    assert_eq!(inv.scope, ScopeClaim::Unscoped);
    let out = serde_json::to_value(&inv).unwrap();
    assert!(out.get("scope").is_none(), "{out}");
}

/// Every production line that names `ScopeClaim::Unscoped` says why with `// unscoped: <class>`; the placeholder
/// `// scope: supplied by the call` no longer exists (the six scope-capable sites take the call's claim). The one other place is the
/// invocation decoder's default.
#[test]
fn only_the_invocation_decoder_names_unscoped_by_default() {
    let root = src_root();
    let mut files = Vec::new();
    rust_files(&root, &mut files);
    let mut unmarked = Vec::new();
    let mut decoder = 0;
    for f in files {
        let rel = f
            .strip_prefix(&root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let src = std::fs::read_to_string(&f).unwrap();
        let masked = without_test_modules(&strip(&src));
        let code: Vec<&str> = masked.lines().collect();
        let lines: Vec<&str> = src.lines().collect();
        for (i, l) in lines.iter().enumerate() {
            if !code
                .get(i)
                .is_some_and(|c| c.contains("ScopeClaim::Unscoped"))
            {
                continue;
            }
            let near = |s: &&str| s.contains("// unscoped:");
            assert!(
                !l.contains("scope: supplied by the call")
                    && !(i > 0 && lines[i - 1].contains("scope: supplied by the call")),
                "a placeholder is left at {rel}:{}",
                i + 1
            );
            let marked = near(l) || (i > 0 && near(&lines[i - 1]));
            if rel == "jobs/mod.rs"
                && lines[i.saturating_sub(3)..=i]
                    .iter()
                    .any(|s| s.contains("fn unscoped_claim"))
            {
                decoder += 1;
            } else if !marked {
                unmarked.push(format!("{rel}:{}", i + 1));
            }
        }
    }
    assert_eq!(
        decoder, 1,
        "the decoder default is the one place that names Unscoped without a marker"
    );
    assert!(
        unmarked.is_empty(),
        "ScopeClaim::Unscoped without a class comment: {unmarked:?}"
    );
}

/// The argument text of every production `.mint_job_with_services(` call, as `(file, fn, arguments)` (comments and strings blanked).
fn job_mint_calls() -> Vec<(String, String, String)> {
    let root = src_root();
    let mut files = Vec::new();
    rust_files(&root, &mut files);
    let mut out = Vec::new();
    for f in files {
        let rel = f
            .strip_prefix(&root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let text = without_test_modules(&strip(&std::fs::read_to_string(&f).unwrap()));
        let needle = ".mint_job_with_services(";
        let mut from = 0;
        while let Some(at) = text[from..].find(needle) {
            let open = from + at + needle.len();
            let mut depth = 1;
            let mut end = open;
            for (i, c) in text[open..].char_indices() {
                match c {
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            end = open + i;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            out.push((
                rel.clone(),
                enclosing_fn(&text, open),
                text[open..end].to_string(),
            ));
            from = end;
        }
    }
    out
}

/// A Job token is minted with the scope of the invocation it belongs to, never a literal `Unscoped`: a scoped call yields a scoped
/// token. There are exactly the two Job runners' call sites, and each passes `&inv.scope`.
#[test]
fn no_scoped_call_path_mints_a_broker_job_token() {
    let calls = job_mint_calls();
    let sites: Vec<_> = calls
        .iter()
        .map(|(f, n, _)| (f.as_str(), n.as_str()))
        .collect();
    assert_eq!(
        sites,
        vec![
            ("jobs/k8s/background.rs", "start_bg"),
            ("jobs/k8s/foreground.rs", "attempt_with")
        ],
        "{calls:?}"
    );
    for (file, name, args) in &calls {
        let last = args
            .rsplit(',')
            .find(|a| !a.trim().is_empty())
            .unwrap()
            .trim();
        assert_eq!(
            last, "&inv.scope",
            "{file}::{name} must pass the invocation's own scope: {args}"
        );
        assert!(!args.contains("Unscoped"), "{file}::{name}: {args}");
    }
}

/// The foreground runner refuses a token-bearing Job that carries no registered id before it mints.
#[test]
fn the_foreground_runner_checks_for_a_registered_id_before_it_mints() {
    let src = std::fs::read_to_string(src_root().join("jobs/k8s/foreground.rs")).unwrap();
    let text = without_test_modules(&strip(&src));
    let body = &text[text.find("fn attempt_with(").expect("attempt_with")..];
    let check = body
        .find("self.token_job_refusal(no_token, inv.job_id)")
        .expect("the id check inside attempt_with");
    let mint = body
        .find(".mint_job_with_services(")
        .expect("the mint inside attempt_with");
    assert!(check < mint, "the id check must come first");
    // The check itself refuses a token-bearing Job with no id.
    let rec = strip(&std::fs::read_to_string(src_root().join("jobs/k8s/pod_record.rs")).unwrap());
    let rec = without_test_modules(&rec);
    let f = &rec[rec
        .find("fn token_job_refusal(")
        .expect("token_job_refusal")..];
    assert!(f.contains("job_id.is_none()"), "the refusal reads the id");
}

/// The unregistered mint is gone: the one broker mint of a Job token names its Job.
#[test]
fn the_job_mint_without_an_id_no_longer_exists() {
    let broker = Path::new(env!("CARGO_MANIFEST_DIR")).join("../broker/src");
    let mut files = Vec::new();
    rust_files(&broker, &mut files);
    for f in files {
        let text = strip(&std::fs::read_to_string(&f).unwrap());
        assert!(
            !text.contains("fn mint_with_services("),
            "{} still defines mint_with_services",
            f.display()
        );
    }
    let mut files = Vec::new();
    rust_files(&src_root(), &mut files);
    for f in files {
        let text = strip(&std::fs::read_to_string(&f).unwrap());
        assert!(
            !text.contains(".mint_with_services("),
            "{} still calls mint_with_services",
            f.display()
        );
    }
}

/// Every production `DelegationClaims { .. }` literal as `(file, enclosing fn, body)` (comments and strings blanked, test modules
/// removed). A literal in a `..base` form would show here with its `..` in the body.
fn delegation_literals() -> Vec<(String, String, String)> {
    let root = src_root();
    let mut files = Vec::new();
    rust_files(&root, &mut files);
    let mut out = Vec::new();
    for f in files {
        let rel = f
            .strip_prefix(&root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let text = without_test_modules(&strip(&std::fs::read_to_string(&f).unwrap()));
        let needle = "DelegationClaims {";
        let mut from = 0;
        while let Some(at) = text[from..].find(needle) {
            let pos = from + at;
            let open = pos + needle.len();
            let mut depth = 1;
            let mut end = open;
            for (i, c) in text[open..].char_indices() {
                match c {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            end = open + i;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            out.push((
                rel.clone(),
                enclosing_fn(&text, pos),
                text[open..end].to_string(),
            ));
            from = end;
        }
    }
    out
}

/// Spec docs/specs/2026-12-26-v2-task-budgets.md TQ14: the delegation sites inside a task tree carry the claim, the three
/// service-mode sites never do.
#[test]
fn no_service_mode_site_mints_a_tree() {
    let lits = delegation_literals();
    for (file, name) in [
        ("turn/delegation.rs", "service_delegation"),
        ("gateway/exchange.rs", "exchanged_claims"),
        ("admin/service_token_routes.rs", "mint"),
    ] {
        let hits: Vec<_> = lits
            .iter()
            .filter(|(f, n, _)| f == file && n == name)
            .collect();
        assert_eq!(hits.len(), 1, "{file}::{name}: {lits:?}");
        assert!(
            hits[0].2.contains("tree: None"),
            "{file}::{name} must say tree: None"
        );
    }
}

#[test]
fn the_tree_sites_derive_tree_and_never_hard_code_none() {
    let lits = delegation_literals();
    for (file, name, want) in [
        (
            "turn/delegation.rs",
            "turn_delegation",
            "tree: ctx.budget_root()",
        ),
        (
            "turn/delegation.rs",
            "job_task_delegation",
            "tree: ctx.budget_root()",
        ),
        ("gateway/mcp.rs", "mint_child", "tree: claims.tree.clone()"),
        ("gateway/tasks.rs", "delegation_run", "tree: live.budgeted"),
    ] {
        let hits: Vec<_> = lits
            .iter()
            .filter(|(f, n, _)| f == file && n == name)
            .collect();
        assert_eq!(hits.len(), 1, "{file}::{name}: {lits:?}");
        assert!(
            hits[0].2.contains(want),
            "{file}::{name} must contain `{want}`: {}",
            hits[0].2
        );
    }
}

#[test]
fn every_delegation_literal_sets_tree_explicitly() {
    let lits = delegation_literals();
    assert_eq!(
        lits.len(),
        7,
        "the seven delegation sites of the spec: {lits:?}"
    );
    for (file, name, body) in &lits {
        assert!(body.contains("tree:"), "{file}::{name} omits tree");
        assert!(
            !body.contains(".."),
            "{file}::{name} builds from a base literal"
        );
    }
}

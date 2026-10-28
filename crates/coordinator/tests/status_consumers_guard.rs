//! Structural guard for R11: a new status value ('pending') is a fail-open risk wherever code tests the NEGATIVE of
//! "can act". Every can-act site must say `= 'active'`; none may say "not disabled". `principal_erase.rs` and the erase
//! route legitimately require `disabled` (`!= "disabled"` => NotDisabled) and are not matched by these patterns.
//!
//! Known limits: this matches text, so it does not see the Rust-side `!= "disabled"` at the two erase sites
//! (intentionally allowed), nor a positive list that wrongly includes pending such as `status IN ('active','pending')`,
//! nor a negation spelled across lines. The per-surface tests (`registration_pending_cannot_act.rs` and the pending
//! twins of the disabled-user tests) are the real evidence; this guard is a tripwire for the obvious regression.

use std::path::{Path, PathBuf};

fn rust_sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            if p.file_name().is_some_and(|n| n == "tests" || n == "target" || n == "bin") {
                continue;
            }
            rust_sources(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

const FORBIDDEN: [&str; 5] = [
    "!= 'disabled'",
    "<> 'disabled'",
    "NOT IN ('disabled'",
    "== \"disabled\"",
    "!= \\\"disabled\\\"",
];

fn offenders(root: &Path) -> Vec<String> {
    let mut files = vec![];
    rust_sources(root, &mut files);
    let mut bad = vec![];
    for f in files {
        let src = std::fs::read_to_string(&f).unwrap();
        for (i, line) in src.lines().enumerate() {
            if line.trim_start().starts_with("//") {
                continue;
            }
            for pat in FORBIDDEN {
                if line.contains(pat) {
                    bad.push(format!("{}:{}: {}", f.display(), i + 1, line.trim()));
                }
            }
        }
    }
    bad
}

#[test]
fn no_can_act_site_tests_the_negative_of_disabled() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut bad = vec![];
    for c in ["coordinator", "store", "policy"] {
        let root = crates.join(c).join("src");
        assert!(root.is_dir(), "scan root missing: {}", root.display());
        bad.extend(offenders(&root));
    }
    assert!(bad.is_empty(), "these sites would admit a 'pending' user:\n{}", bad.join("\n"));
}

#[test]
fn the_guard_would_catch_a_planted_offender() {
    let dir = std::env::temp_dir().join(format!("status-guard-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("x.rs"), "fn f() { let q = \"SELECT 1 FROM u WHERE status != 'disabled'\"; }\n").unwrap();
    assert_eq!(offenders(&dir).len(), 1, "positive control for the scanner");
    std::fs::remove_dir_all(&dir).unwrap();
}

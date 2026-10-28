//! Structural guard for R11: a new status value ('pending') is a fail-open risk wherever code tests the NEGATIVE of
//! "can act". Every can-act site must say `= 'active'`; none may say "not disabled". `principal_erase.rs` and the erase
//! route legitimately require `disabled` (`!= "disabled"` => NotDisabled) and are not matched by these patterns.
//!
//! Scope: every `src/` tree of every crate under `crates/` (binaries included; only `tests/` dirs and comment lines are
//! skipped). Matching is on the line with ALL whitespace removed, so `status  !=  'disabled'` cannot slip through.
//!
//! Known limits: this matches text, so it does not see the Rust-side `!= "disabled"` at the two erase sites
//! (intentionally allowed), nor a positive list that wrongly includes pending such as `status IN ('active','pending')`,
//! nor a negation spelled across lines, nor `NOT (status = 'disabled')`, nor a negation of some OTHER status
//! (`!= 'rejected'`), nor a typed-enum comparison, nor a status read into a variable and tested elsewhere. The per-surface
//! tests (`registration_pending_cannot_act.rs` and the pending twins of the disabled-user tests) are the real evidence;
//! this guard is a tripwire for the obvious regression.

use std::path::{Path, PathBuf};

fn rust_sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            if p.file_name().is_some_and(|n| n == "tests") {
                continue;
            }
            rust_sources(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

/// Matched against the line with every whitespace character removed.
const FORBIDDEN: [&str; 7] = [
    "!='disabled'",
    "<>'disabled'",
    "NOTIN('disabled'",
    "ISDISTINCTFROM'disabled'",
    "==\"disabled\"",
    "!=\\\"disabled\\\"",
    "<>\\\"disabled\\\"",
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
            let squashed: String = line.chars().filter(|c| !c.is_whitespace()).collect();
            if FORBIDDEN.iter().any(|pat| squashed.contains(pat)) {
                bad.push(format!("{}:{}: {}", f.display(), i + 1, line.trim()));
            }
        }
    }
    bad
}

#[test]
fn no_can_act_site_tests_the_negative_of_disabled() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut bad = vec![];
    let mut scanned = 0;
    for entry in std::fs::read_dir(&crates).unwrap() {
        let root = entry.unwrap().path().join("src");
        if root.is_dir() {
            scanned += 1;
            bad.extend(offenders(&root));
        }
    }
    assert!(scanned >= 5, "expected to scan every crate's src/, scanned {scanned}");
    assert!(bad.is_empty(), "these sites would admit a 'pending' user:\n{}", bad.join("\n"));
}

#[test]
fn the_guard_would_catch_a_planted_offender() {
    let dir = tempfile::tempdir().unwrap();
    // A `bin/` subdirectory is scanned too.
    std::fs::create_dir(dir.path().join("bin")).unwrap();
    for (n, pat) in FORBIDDEN.iter().enumerate() {
        // Re-insert some whitespace so the whitespace-insensitive match is exercised as well.
        let spaced = pat.replace("!=", " != ").replace("<>", " <> ").replace("==", " == ");
        for (m, text) in [pat.to_string(), spaced].into_iter().enumerate() {
            let sub = if m == 0 { "" } else { "bin" };
            std::fs::write(dir.path().join(sub).join(format!("p{n}_{m}.rs")), format!("fn f() {{ let q = r#\"x {text}\"#; }}\n")).unwrap();
        }
    }
    assert_eq!(offenders(dir.path()).len(), FORBIDDEN.len() * 2, "every pattern fires, plain and spaced, in src and bin/");
    std::fs::write(dir.path().join("c.rs"), "// WHERE status != 'disabled'\n").unwrap();
    std::fs::write(dir.path().join("ok.rs"), "fn f() { let q = \"status = 'active'\"; }\n").unwrap();
    assert_eq!(offenders(dir.path()).len(), FORBIDDEN.len() * 2, "comment-only lines and positive checks are not flagged");
}

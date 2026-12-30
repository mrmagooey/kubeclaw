//! A source scan (docs-test style, no database): the statements that write `capability_manifest` appear only in the files the
//! mandatory-hook spec (docs/specs/2026-10-30-v2-mandatory-hook-coverage.md 4.3) audited. A new writer elsewhere must route
//! through the admin routes (which enforce `admin:roles` for a mandatory hook) or be added here deliberately.
use std::path::{Path, PathBuf};

const ALLOWED: [&str; 2] = ["crates/store/src/registry.rs", "crates/store/src/fixture.rs"];

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent().unwrap().parent().unwrap().to_path_buf()
}

/// `text` without its top-level unit-test modules: each `#[cfg(test)]` line at column 0 that is followed by a `mod` line, up to
/// and including the next line that is `}` at column 0 (rustfmt's close of a top-level item). A test module's fixture writes are
/// not production writers; an inline `#[cfg(test)]` item is kept.
fn without_test_modules(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = Vec::with_capacity(lines.len());
    let mut i = 0;
    while i < lines.len() {
        let starts_test_mod = lines[i] == "#[cfg(test)]" && lines.get(i + 1).is_some_and(|l| l.starts_with("mod ") || l.starts_with("pub mod "));
        if starts_test_mod {
            i += 2;
            while i < lines.len() && lines[i] != "}" {
                i += 1;
            }
            i += 1;
        } else {
            out.push(lines[i]);
            i += 1;
        }
    }
    out.join("\n")
}

/// True when `text` (unit-test modules removed, whitespace collapsed, lower-cased) contains a statement writing
/// `capability_manifest`.
fn writes_capability_manifest(text: &str) -> bool {
    let norm = without_test_modules(text).split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
    ["insert into capability_manifest", "update capability_manifest", "delete from capability_manifest"].iter().any(|n| norm.contains(n))
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        let name = e.file_name().to_string_lossy().to_string();
        if p.is_dir() {
            if !matches!(name.as_str(), "target" | ".git" | "node_modules" | "tests") {
                walk(&p, out);
            }
        } else if matches!(p.extension().and_then(|x| x.to_str()), Some("rs" | "sql" | "sh" | "py" | "yaml" | "yml" | "json")) {
            out.push(p);
        }
    }
}

#[test]
fn the_scanner_recognises_the_statements_across_case_and_line_breaks() {
    assert!(writes_capability_manifest("INSERT INTO capability_manifest (name)"));
    assert!(writes_capability_manifest("update\n    capability_manifest SET hooks = $1"));
    assert!(writes_capability_manifest("DELETE FROM   capability_manifest WHERE name = $1"));
    assert!(!writes_capability_manifest("SELECT name FROM capability_manifest"));
    assert!(!writes_capability_manifest("INSERT INTO capability_health (name)"));
}

#[test]
fn a_unit_test_module_is_not_a_writer_but_code_after_it_and_inline_test_items_are_scanned() {
    let in_test_mod = "fn f() {}\n#[cfg(test)]\nmod tests {\n    fn g() {\n        q(\"INSERT INTO capability_manifest (name)\");\n    }\n}\n";
    assert!(!writes_capability_manifest(in_test_mod));
    let after = format!("{in_test_mod}fn h() {{\n    q(\"DELETE FROM capability_manifest\");\n}}\n");
    assert!(writes_capability_manifest(&after), "production code after a test module is still scanned");
    let inline = "#[cfg(test)]\nfn helper() {}\nfn p() {\n    q(\"UPDATE capability_manifest SET hooks = 1\");\n}\n";
    assert!(writes_capability_manifest(inline), "an inline #[cfg(test)] item hides nothing after it");
}

#[test]
fn capability_manifest_is_written_only_by_the_audited_files() {
    let root = repo_root();
    let mut files = Vec::new();
    for d in ["crates", "deploy", "scripts", "reference", "conformance"] {
        walk(&root.join(d), &mut files);
    }
    let mut writers: Vec<String> = files
        .iter()
        .filter(|p| p.strip_prefix(&root).ok().is_some_and(|r| !r.starts_with("crates") || r.components().nth(2).is_some_and(|c| c.as_os_str() == "src")))
        .filter(|p| std::fs::read_to_string(p).map(|t| writes_capability_manifest(&t)).unwrap_or(false))
        .map(|p| p.strip_prefix(&root).unwrap().to_string_lossy().to_string())
        .collect();
    writers.sort();
    let unexpected: Vec<&String> = writers.iter().filter(|w| !ALLOWED.contains(&w.as_str())).collect();
    assert!(unexpected.is_empty(), "new writer(s) of capability_manifest outside the audited files: {unexpected:?}");
    // positive control: the scan really finds the audited writers (a broken walker would pass the assertion above vacuously)
    for a in ALLOWED {
        assert!(writers.iter().any(|w| w == a), "the scan no longer sees the audited writer {a}: {writers:?}");
    }
}

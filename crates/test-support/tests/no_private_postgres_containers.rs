//! Guard: every Postgres-backed test must go through `kubeclaw-test-support`.
//! Scans the whole repo (outside `crates/test-support`) and fails, naming
//! `path:line`, if any `.rs` file or `Cargo.toml` mentions `testcontainers`
//! in code, if a `.rs` file starts a `Postgres::default()` container, or if
//! `crates/store/src` mentions `kubeclaw_test_support` (store's lib tests must
//! not use it: test-support depends on store, so a lib-test build would link
//! two copies of the crate; see crates/store/Cargo.toml).
//!
//! Comment handling is deliberately crude: everything after the first `//`
//! (`.rs`) or `#` (`Cargo.toml`) on a line is ignored, so a string literal
//! containing those markers before a mention can hide a hit. This is a
//! tripwire against accidents, not a parser. Unreadable or non-UTF-8 files and
//! directories fail the guard (fail closed).

use std::fs;
use std::path::{Path, PathBuf};

fn walk(dir: &Path, out: &mut Vec<PathBuf>, problems: &mut Vec<String>) {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) => {
            problems.push(format!("{}: unreadable directory: {e}", dir.display()));
            return;
        }
    };
    for e in entries.flatten() {
        let p = e.path();
        let name = e.file_name().to_string_lossy().into_owned();
        let Ok(md) = fs::symlink_metadata(&p) else {
            problems.push(format!("{}: cannot stat", p.display()));
            continue;
        };
        if md.file_type().is_symlink() {
            continue;
        }
        if md.is_dir() {
            if name.starts_with("target") || name.starts_with('.') || name == "node_modules" {
                continue;
            }
            walk(&p, out, problems);
        } else {
            out.push(p);
        }
    }
}

/// Returns one `path:line: <pattern>: <line>` entry per violation (or per
/// unreadable path) under `root`, excluding `crates/test-support`.
fn scan(root: &Path) -> Vec<String> {
    // Needle built at runtime so this file never matches itself.
    let pg = format!("{}::default()", "Postgres");
    let tc = "testcontainers";
    let kts = "kubeclaw_test_support";
    let own = root.join("crates").join("test-support");
    let store_src = root.join("crates").join("store").join("src");
    let mut all = Vec::new();
    let mut bad = Vec::new();
    walk(root, &mut all, &mut bad);
    for p in all.into_iter().filter(|p| !p.starts_with(&own)) {
        let is_rs = p.extension().is_some_and(|e| e == "rs");
        let is_toml = p.file_name().is_some_and(|n| n == "Cargo.toml");
        if !is_rs && !is_toml {
            continue;
        }
        let s = match fs::read_to_string(&p) {
            Ok(s) => s,
            Err(e) => {
                bad.push(format!("{}: unreadable or non-UTF-8: {e}", p.display()));
                continue;
            }
        };
        let comment = if is_rs { "//" } else { "#" };
        let in_store_src = p.starts_with(&store_src);
        for (i, l) in s.lines().enumerate() {
            let code = l.split(comment).next().unwrap_or("");
            let mut pats: Vec<&str> = Vec::new();
            if code.contains(tc) {
                pats.push(tc);
            }
            if is_rs && code.contains(pg.as_str()) {
                pats.push(pg.as_str());
            }
            if in_store_src && code.contains(kts) {
                pats.push(kts);
            }
            for pat in pats {
                bad.push(format!("{}:{}: {pat}: {}", p.display(), i + 1, l.trim()));
            }
        }
    }
    bad.sort();
    bad
}

fn repo_root() -> PathBuf {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .canonicalize()
        .expect("repo root");
    let manifest = fs::read_to_string(root.join("Cargo.toml"))
        .unwrap_or_else(|e| panic!("{}/Cargo.toml unreadable: {e}", root.display()));
    assert!(
        manifest.contains("[workspace]"),
        "{} is not the workspace root (no [workspace] in its Cargo.toml); the guard would scan the wrong tree",
        root.display()
    );
    root
}

#[test]
fn no_private_postgres_containers_anywhere_in_the_repo() {
    let bad = scan(&repo_root());
    assert!(
        bad.is_empty(),
        "use kubeclaw_test_support::fresh_db; only crates/test-support may use testcontainers, and crates/store/src must not use test-support. Found:\n{}",
        bad.join("\n")
    );
}

struct Tmp(PathBuf);
impl Tmp {
    fn new(tag: &str) -> Self {
        let d = std::env::temp_dir().join(format!("pg-guard-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        Tmp(d)
    }
    fn write(&self, rel: &str, body: &[u8]) -> String {
        let p = self.0.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, body).unwrap();
        p.display().to_string()
    }
}
impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn every_violation_form_is_reported_with_path_and_line() {
    let t = Tmp::new("violations");
    let cases: [(&str, &str); 9] = [
        (
            "crates/a/Cargo.toml",
            "[dev-dependencies.testcontainers]\nversion = \"1\"\n",
        ),
        (
            "crates/b/Cargo.toml",
            "[dev-dependencies]\ntc = { package = \"testcontainers\", version = \"1\" }\n",
        ),
        (
            "crates/c/Cargo.toml",
            "dev-dependencies.testcontainers = \"1\"\n",
        ),
        (
            "Cargo.toml",
            "[workspace.dependencies]\ntestcontainers = \"1\"\n",
        ),
        (
            "crates/d/tests/x.rs",
            "use ::testcontainers::runners::AsyncRunner;\n",
        ),
        ("crates/e/tests/x.rs", "extern crate testcontainers;\n"),
        (
            "e2e/tests/y.rs",
            "let _ = testcontainers_modules::postgres::Postgres::default();\n",
        ),
        (
            "crates/f/tests/z.rs",
            "use {testcontainers::core::IntoContainerPort};\n",
        ),
        (
            "crates/store/src/g.rs",
            "#[cfg(test)]\nmod t { use kubeclaw_test_support::fresh_db; }\n",
        ),
    ];
    let paths: Vec<String> = cases
        .iter()
        .map(|(rel, body)| t.write(rel, body.as_bytes()))
        .collect();
    let found = scan(&t.0);
    for p in &paths {
        let prefix = format!("{p}:");
        assert!(
            found.iter().any(|f| f.starts_with(&prefix)),
            "{p} not reported; got {found:#?}"
        );
    }
    // The line number and pattern are part of the report.
    let rs = &paths[5];
    assert!(
        found.contains(&format!(
            "{rs}:1: testcontainers: extern crate testcontainers;"
        )),
        "{found:#?}"
    );
    let store = &paths[8];
    assert!(
        found
            .iter()
            .any(|f| f.starts_with(&format!("{store}:2: kubeclaw_test_support:"))),
        "{found:#?}"
    );
}

#[test]
fn test_support_use_outside_store_src_is_allowed() {
    let t = Tmp::new("kts-ok");
    t.write(
        "crates/store/tests/x.rs",
        b"use kubeclaw_test_support::fresh_db;\n",
    );
    t.write(
        "crates/coordinator/src/x.rs",
        b"use kubeclaw_test_support::fresh_db;\n",
    );
    assert_eq!(scan(&t.0), Vec::<String>::new());
}

#[test]
fn comments_and_the_test_support_crate_are_not_flagged() {
    let t = Tmp::new("clean");
    t.write(
        "crates/a/tests/x.rs",
        b"// testcontainers is mentioned here\nfn f() {} // testcontainers\n",
    );
    t.write(
        "crates/a/Cargo.toml",
        b"# testcontainers lives in test-support\n[dev-dependencies]\nfoo = \"1\" # not testcontainers\n",
    );
    t.write(
        "crates/test-support/Cargo.toml",
        b"testcontainers = \"1\"\n",
    );
    t.write(
        "crates/test-support/src/lib.rs",
        b"use testcontainers::x;\n",
    );
    t.write("target/debug/x.rs", b"use testcontainers::x;\n");
    assert_eq!(scan(&t.0), Vec::<String>::new());
}

#[test]
fn unreadable_files_fail_closed() {
    let t = Tmp::new("nonutf8");
    let p = t.write("crates/a/tests/x.rs", &[0xff, 0xfe, 0x00, b'x']);
    let found = scan(&t.0);
    assert!(
        found
            .iter()
            .any(|f| f.starts_with(&format!("{p}: unreadable"))),
        "{found:#?}"
    );
}

//! Source scan for the target-scope choke point (docs/specs/2026-12-24-v2-task-target-scope.md TS8): every production `NewTask`
//! constructor passes `scope_from`, only the API-key start passes `None`, and the copy never reads `parent_task_id`.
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

/// The text of every `NewTask { ... }` literal in `src`, up to its matching closing brace.
fn literals(src: &str) -> Vec<&str> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(i) = src[from..].find("NewTask {") {
        let start = from + i;
        let open = start + "NewTask ".len();
        let mut depth = 0usize;
        let mut end = open;
        for (k, c) in src[open..].char_indices() {
            match c {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        end = open + k + 1;
                        break;
                    }
                }
                _ => {}
            }
        }
        found.push(&src[start..end]);
        from = end;
    }
    found
}

#[test]
fn scope_from_none_only_for_the_api_key_start() {
    let mut files = Vec::new();
    rust_files(&src_root(), &mut files);
    let mut seen: Vec<(String, bool)> = Vec::new();
    for f in files {
        let src = std::fs::read_to_string(&f).unwrap();
        for lit in literals(&src) {
            if lit.contains("struct") {
                continue;
            }
            assert!(
                lit.contains("scope_from:"),
                "{} has a NewTask literal without scope_from",
                f.display()
            );
            let none = lit.contains("scope_from: None");
            seen.push((f.file_name().unwrap().to_string_lossy().into_owned(), none));
        }
    }
    assert_eq!(seen.len(), 5, "the five production constructors: {seen:?}");
    let nones: Vec<_> = seen.iter().filter(|(_, n)| *n).collect();
    assert_eq!(nones.len(), 1, "{seen:?}");
    assert_eq!(nones[0].0, "api.rs", "{seen:?}");
}

#[test]
fn the_copy_never_reads_the_parent_link() {
    let store = Path::new(env!("CARGO_MANIFEST_DIR")).join("../store/src/task.rs");
    let src = std::fs::read_to_string(store).unwrap();
    let lines: Vec<_> = src
        .lines()
        .filter(|l| l.contains("SELECT target_scope"))
        .collect();
    assert_eq!(lines.len(), 1, "the one copy subselect: {lines:?}");
    assert!(lines[0].contains("$19::uuid"), "{}", lines[0]);
    assert!(!lines[0].contains("parent"), "{}", lines[0]);
}

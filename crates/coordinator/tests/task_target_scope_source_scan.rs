//! Source scan for the target-scope choke point (docs/specs/2026-12-24-v2-task-target-scope.md TS8): every production `NewTask`
//! constructor passes `scope_from`, only the API-key start may pass no scope task (the bound task of a task-bound direct tool call,
//! docs/specs/2027-01-01-v2-task-bound-tool-calls.md, else none), no constructor passes a bare `None`, and the copy never reads
//! `parent_task_id`.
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
fn no_constructor_passes_a_bare_none_and_the_api_key_start_passes_the_bound_task() {
    let mut files = Vec::new();
    rust_files(&src_root(), &mut files);
    let mut seen: Vec<(String, bool)> = Vec::new();
    for f in files {
        let src = std::fs::read_to_string(&f).unwrap();
        // Production code only: everything from the file's first inline test module on is a test fixture.
        let src = src
            .find("\n#[cfg(test)]\nmod ")
            .map_or(src.as_str(), |i| &src[..i]);
        for lit in literals(src) {
            if lit.contains("struct") {
                continue;
            }
            assert!(
                lit.contains("scope_from:"),
                "{} has a NewTask literal without scope_from",
                f.display()
            );
            let none = lit.contains("scope_from: None");
            let name = f.file_name().unwrap().to_string_lossy().into_owned();
            // The exact expression each constructor passes: the locked parent for a capability-started run, the call's scope task for
            // the model-started ones, the bound task (or nothing) for the API-key start. A different expression is a different scope
            // source.
            let want = match name.as_str() {
                "capability_bg.rs" => "scope_from: Some(parent.id.0),",
                "api.rs" => "scope_from: bound.as_ref().map(|b| b.task),",
                "create.rs" | "background.rs" | "mod.rs" => "scope_from: ctx.scope_task(),",
                other => panic!("an unexpected NewTask constructor in {other}"),
            };
            assert_eq!(lit.matches("scope_from:").count(), 1, "{name}");
            assert!(lit.contains(want), "{name} must pass exactly `{want}`");
            seen.push((name, none));
        }
    }
    assert_eq!(seen.len(), 5, "the five production constructors: {seen:?}");
    let nones: Vec<_> = seen.iter().filter(|(_, n)| *n).collect();
    assert!(nones.is_empty(), "{seen:?}");
}

#[test]
fn the_copy_never_reads_the_parent_link() {
    let store = Path::new(env!("CARGO_MANIFEST_DIR")).join("../store/src/task.rs");
    let src = std::fs::read_to_string(store).unwrap();
    let lines: Vec<_> = src
        .lines()
        .filter(|l| l.contains("(SELECT target_scope FROM"))
        .collect();
    assert_eq!(lines.len(), 1, "the one copy subselect: {lines:?}");
    assert!(lines[0].contains("$19::uuid"), "{}", lines[0]);
    assert!(!lines[0].contains("parent"), "{}", lines[0]);
}

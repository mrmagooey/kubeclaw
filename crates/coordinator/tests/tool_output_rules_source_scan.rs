//! Source scans that pin the choke point of the tool output rules (docs/specs/2026-11-29-v2-tool-output-rules.md 14): the store's
//! task-result writers and the agent-run preview writer are reached only through `task/store_result.rs`; the prefiltered variants have
//! exactly the callers the spec names; the test-only `finish` helpers are not used by production code; every `Executed` carries its
//! `filtered` flag. Comments and string literals are blanked first, so a mention in a doc or a message never counts.
use std::path::{Path, PathBuf};

fn src_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            rust_files(&p, out);
        } else if p.extension().is_some_and(|e| e == "rs") {
            out.push(p);
        }
    }
}

/// `src` with every comment and every string or char literal blanked (newlines kept, so line numbers hold).
fn strip(src: &str) -> String {
    strip_collecting(src, &mut Vec::new())
}

/// `strip`, also collecting the content of every string literal as `(offset in the stripped text, content)`.
fn strip_collecting(src: &str, literals: &mut Vec<(usize, String)>) -> String {
    let b: Vec<char> = src.chars().collect();
    let mut out = String::with_capacity(src.len());
    let mut i = 0;
    let blank = |c: char| if c == '\n' { '\n' } else { ' ' };
    while i < b.len() {
        let c = b[i];
        let next = b.get(i + 1).copied();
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
        } else if c == 'r' && (next == Some('"') || next == Some('#')) && is_raw_string_start(&b, i) {
            let mut j = i + 1;
            let mut hashes = 0;
            while b[j] == '#' {
                hashes += 1;
                j += 1;
            }
            // b[j] is the opening quote
            out.extend(std::iter::repeat_n(' ', j + 1 - i));
            i = j + 1;
            let (at, mut content) = (out.len(), String::new());
            while i < b.len() {
                if b[i] == '"' && (0..hashes).all(|k| b.get(i + 1 + k) == Some(&'#')) {
                    out.extend(std::iter::repeat_n(' ', 1 + hashes));
                    i += 1 + hashes;
                    break;
                }
                content.push(b[i]);
                out.push(blank(b[i]));
                i += 1;
            }
            literals.push((at, content));
        } else if c == '"' {
            out.push(' ');
            i += 1;
            let (at, mut content) = (out.len(), String::new());
            while i < b.len() && b[i] != '"' {
                if b[i] == '\\' && i + 1 < b.len() {
                    out.push(' ');
                    out.push(blank(b[i + 1]));
                    content.push(b[i + 1]);
                    i += 2;
                } else {
                    content.push(b[i]);
                    out.push(blank(b[i]));
                    i += 1;
                }
            }
            literals.push((at, content));
            out.push(' ');
            i += 1;
        } else if c == '\'' {
            // A char literal (`'x'`, `'\n'`, `'\''`) is blanked; a lifetime (`'a`) is left alone.
            let is_char = matches!((next, b.get(i + 2)), (Some('\\'), _) | (Some(_), Some('\'')));
            if is_char {
                out.push(' ');
                i += 1;
                while i < b.len() && b[i] != '\'' {
                    if b[i] == '\\' && i + 1 < b.len() {
                        out.push_str("  ");
                        i += 2;
                    } else {
                        out.push(' ');
                        i += 1;
                    }
                }
                out.push(' ');
                i += 1;
            } else {
                out.push(c);
                i += 1;
            }
        } else {
            out.push(c);
            i += 1;
        }
    }
    out
}

fn is_raw_string_start(b: &[char], i: usize) -> bool {
    // `r"`, `r#"`, `r##"` and not the tail of an identifier such as `bar"`.
    if i > 0 && (b[i - 1].is_alphanumeric() || b[i - 1] == '_') {
        return false;
    }
    let mut j = i + 1;
    while b.get(j) == Some(&'#') {
        j += 1;
    }
    b.get(j) == Some(&'"')
}

struct File {
    rel: String,
    code: String,
}

fn files() -> Vec<File> {
    let root = src_root();
    let mut all = Vec::new();
    rust_files(&root, &mut all);
    assert!(all.len() > 50, "the scan found only {} files", all.len());
    all.into_iter()
        .map(|p| File { rel: p.strip_prefix(&root).unwrap().to_string_lossy().replace('\\', "/"), code: strip(&std::fs::read_to_string(&p).unwrap()) })
        .collect()
}

/// The sources of every crate except the store (`crates/*/src`), stripped; `rel` is `<crate>/src/...`.
fn workspace_files_outside_store() -> Vec<File> {
    workspace_sources().into_iter().map(|(rel, raw)| File { rel, code: strip(&raw) }).collect()
}

fn workspace_sources() -> Vec<(String, String)> {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("crates dir").to_path_buf();
    let mut dirs: Vec<_> = std::fs::read_dir(&crates).unwrap().map(|e| e.unwrap().path()).collect();
    dirs.sort();
    let mut out = Vec::new();
    for dir in dirs {
        let name = dir.file_name().unwrap().to_string_lossy().to_string();
        let src = dir.join("src");
        if name == "store" || !src.is_dir() {
            continue;
        }
        let mut all = Vec::new();
        rust_files(&src, &mut all);
        for p in all {
            out.push((format!("{name}/src/{}", p.strip_prefix(&src).unwrap().to_string_lossy().replace('\\', "/")), std::fs::read_to_string(&p).unwrap()));
        }
    }
    assert!(out.iter().any(|(rel, _)| rel.starts_with("coordinator/src/")), "the scan found no coordinator sources");
    out
}

/// `(line, text)` of each line of `code` that holds `needle`.
fn lines_with(code: &str, needle: &str) -> Vec<(usize, String)> {
    code.lines().enumerate().filter(|(_, l)| l.contains(needle)).map(|(n, l)| (n + 1, l.trim().to_string())).collect()
}

fn count(code: &str, needle: &str) -> usize {
    code.matches(needle).count()
}

#[test]
fn strip_blanks_comments_and_literals_only() {
    let code = strip("let a = 1; // complete_task(x)\nlet s = \"complete_task(\"; let r = r#\"set_result_preview(\"#; let c = '(';\nfoo::complete_task(1); /* set_result_preview( */ 'a: loop {}");
    assert_eq!(count(&code, "complete_task("), 1, "{code}");
    assert_eq!(count(&code, "set_result_preview("), 0, "{code}");
    assert!(code.contains("'a: loop"), "a lifetime survives: {code}");
}

/// The writers of a task result or a run preview: only `task/store_result.rs` may call them, in any crate but the store (which defines them).
fn writer_calls(files: &[File]) -> Vec<String> {
    let writers = ["complete_task(", "complete_task_preferring_output(", "complete_task_in_tx(", "set_result_preview("];
    let mut found = Vec::new();
    for f in files {
        if f.rel == "coordinator/src/task/store_result.rs" {
            continue;
        }
        for w in writers {
            for (line, text) in lines_with(&f.code, w) {
                found.push(format!("{}:{line}: {text}", f.rel));
            }
        }
    }
    found
}

/// `complete_task*` / `set_result_preview` renamed by a `use ... as` (a call by the alias would not match the needles above).
fn writer_aliases(files: &[File]) -> Vec<String> {
    let mut found = Vec::new();
    for f in files {
        let code = &f.code;
        for name in ["complete_task", "set_result_preview"] {
            let mut from = 0;
            while let Some(at) = code[from..].find(name) {
                let start = from + at;
                from = start + name.len();
                // An identifier that merely contains the name as a tail (`foo_complete_task`) is another function.
                if code[..start].chars().next_back().is_some_and(|c| c.is_alphanumeric() || c == '_') {
                    continue;
                }
                let rest = &code[from..];
                let ident_len = rest.find(|c: char| !(c.is_alphanumeric() || c == '_')).unwrap_or(rest.len());
                let after = rest[ident_len..].trim_start();
                if after.starts_with("as ") || after.starts_with("as\n") {
                    found.push(format!("{}:{}: {name}{} as ...", f.rel, code[..start].matches('\n').count() + 1, &rest[..ident_len]));
                }
            }
        }
    }
    found
}

/// SQL string literals naming the task result columns, outside the store: `(file:line, literal head)`. A JSON key such as
/// `"result_preview"` is not SQL (no statement keyword) and is not reported.
fn raw_result_sql(sources: &[(String, String)]) -> Vec<String> {
    let mut found = Vec::new();
    for (rel, raw) in sources {
        let mut literals = Vec::new();
        let stripped = strip_collecting(raw, &mut literals);
        for (offset, content) in literals {
            let upper = content.to_uppercase();
            let names_column = content.contains("result_content") || content.contains("result_preview");
            let is_sql = ["SELECT ", "UPDATE ", "INSERT ", "DELETE ", " FROM ", " SET ", " WHERE "].iter().any(|k| upper.contains(k));
            if names_column && is_sql {
                let line = stripped[..offset].matches('\n').count() + 1;
                found.push(format!("{rel}:{line}: {}", content.trim().chars().take(60).collect::<String>()));
            }
        }
    }
    found
}

#[test]
fn source_scan_writers_only_in_the_wrapper() {
    let all = workspace_files_outside_store();
    let found = writer_calls(&all);
    assert!(found.is_empty(), "a task-result or preview writer is called outside task/store_result.rs:\n{}", found.join("\n"));
    // Positive control: the wrapper itself does call every one of them.
    let wrapper = all.iter().find(|f| f.rel == "coordinator/src/task/store_result.rs").expect("the wrapper exists");
    for w in ["complete_task_preferring_output(", "complete_task_in_tx(", "set_result_preview("] {
        assert!(wrapper.code.contains(w), "the scan can see {w} in the wrapper");
    }
    // Positive control: the check does flag a call elsewhere, in this crate or another.
    for rel in ["coordinator/src/x.rs", "broker/src/x.rs"] {
        let fake = [File { rel: rel.into(), code: strip("fn f() { kubeclaw_store::task::complete_task(p, id); }") }];
        assert_eq!(writer_calls(&fake).len(), 1, "{rel}");
    }
}

#[test]
fn source_scan_no_writer_aliases() {
    let all = workspace_files_outside_store();
    let found = writer_aliases(&all);
    assert!(found.is_empty(), "a result writer is renamed by `use ... as`:\n{}", found.join("\n"));
    // Positive controls: single-line, grouped and multi-line aliases; a plain import and a longer name are fine.
    for bad in [
        "use kubeclaw_store::task::complete_task as done;",
        "use kubeclaw_store::task::{complete_task_in_tx as done, other};",
        "use kubeclaw_store::agent_run::set_result_preview\n    as p;",
        "use kubeclaw_store::task::complete_task_preferring_output as done;",
    ] {
        let fake = [File { rel: "coordinator/src/x.rs".into(), code: strip(bad) }];
        assert_eq!(writer_aliases(&fake).len(), 1, "{bad}");
    }
    for fine in ["use kubeclaw_store::task::complete_task;", "use a::my_complete_task as b;", "fn complete_task_once() {}"] {
        let fake = [File { rel: "coordinator/src/x.rs".into(), code: strip(fine) }];
        assert!(writer_aliases(&fake).is_empty(), "{fine}");
    }
}

#[test]
fn source_scan_no_raw_sql_on_result_columns_outside_the_store() {
    let found = raw_result_sql(&workspace_sources());
    assert!(found.is_empty(), "SQL naming result_content / result_preview outside crates/store:\n{}", found.join("\n"));
    // Positive controls: plain, raw-string and multi-line SQL are found (the strip pass alone would blank them); a JSON key is not.
    let fake = |src: &str| vec![("coordinator/src/x.rs".to_string(), src.to_string())];
    assert_eq!(raw_result_sql(&fake("let q = \"UPDATE task SET result_preview = $1\";")).len(), 1);
    assert_eq!(raw_result_sql(&fake("let q = r#\"SELECT id,\n result_content FROM task\"#;")).len(), 1);
    assert_eq!(raw_result_sql(&fake("let q = \"select result_content from task\";")).len(), 1);
    assert!(raw_result_sql(&fake("let v = json!({\"result_preview\": 1}); // UPDATE task SET result_preview")).is_empty());
}

#[test]
fn source_scan_prefiltered_allow_list() {
    let mut prefiltered: Vec<(String, usize)> = Vec::new();
    let mut previews: Vec<(String, usize)> = Vec::new();
    for f in files() {
        if f.rel == "task/store_result.rs" {
            continue;
        }
        let n = count(&f.code, "Prepared::prefiltered(");
        if n > 0 {
            prefiltered.push((f.rel.clone(), n));
        }
        let m = count(&f.code, "set_preview_prefiltered(");
        if m > 0 {
            previews.push((f.rel.clone(), m));
        }
    }
    // `complete_task_once` (the recovery and the sweep), `end_failed` (a fixed failure text) and the park-ended completion (empty content).
    assert_eq!(prefiltered, vec![("task/agent.rs".to_string(), 3)], "Prepared::prefiltered callers");
    // The foreground run's preview after the guard verdict, and the delivered run's preview after `finish_member`.
    // `turn/body.rs` holds the delivered run's (`inject_task_followups`), `turn/mod.rs` the foreground run's, and `task/delivery.rs` the
    // API run's (the task's stored, already filtered report, written when the delivery worker ends the undeliverable API task).
    previews.sort();
    assert_eq!(
        previews,
        vec![("task/delivery.rs".to_string(), 1), ("turn/body.rs".to_string(), 1), ("turn/mod.rs".to_string(), 1)],
        "set_preview_prefiltered callers"
    );
}

#[test]
fn source_scan_finish_helpers_are_test_only() {
    let mut found = Vec::new();
    for f in files() {
        if f.rel == "task/background.rs" {
            continue;
        }
        for needle in ["background::finish(", "background::finish_with(", "background::{finish", "finish_with("] {
            for (line, text) in lines_with(&f.code, needle) {
                // `finish_with(` also names other helpers' tails (`agent_run::finish_with_retry(` is a different identifier and does not match).
                if needle == "finish_with(" && !text.contains("background") && !text.contains("finish_with(&") {
                    continue;
                }
                found.push(format!("{}:{line}: {text}", f.rel));
            }
        }
    }
    assert!(found.is_empty(), "the test-only task::background::finish helpers are used by production code:\n{}", found.join("\n"));
    let bg = files().into_iter().find(|f| f.rel == "task/background.rs").unwrap();
    assert!(bg.code.contains("pub async fn finish_with_rules("), "the rules-aware helper exists for new tests");
}

#[test]
fn source_scan_every_executed_constructor_sets_filtered() {
    let mut constructors = 0;
    for f in files() {
        let code = &f.code;
        let mut from = 0;
        while let Some(at) = code[from..].find("Executed {") {
            let start = from + at;
            from = start + "Executed {".len();
            let before = code[..start].trim_end();
            if before.ends_with("struct") {
                continue;
            }
            let mut depth = 1;
            let mut end = from;
            for (i, ch) in code[from..].char_indices() {
                match ch {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            end = from + i;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            constructors += 1;
            let body = &code[from..end];
            assert!(
                body.contains("filtered"),
                "{}:{}: an `Executed` is built without its `filtered` field",
                f.rel,
                code[..start].matches('\n').count() + 1
            );
        }
    }
    assert!(constructors >= 2, "the scan found {constructors} Executed constructors (the refused call and finish_call)");
}

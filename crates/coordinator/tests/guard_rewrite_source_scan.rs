//! Source scans for the guard-rewrite pass. In `finish_call` the note naming the rewriting guard is applied twice: before the result
//! guards run, and again after the result verdict and the withheld override, so a replaced or withheld result still leads with it. In
//! the two `on_tool_call` runners the second pass (`combine_rejudge` and its guard phase) comes only after the `Rewritten` let-else, and
//! the digest row is written after the first pass's rows and before the second pass. Comments and string literals are blanked and test
//! modules are cut first.
use std::path::{Path, PathBuf};

fn src_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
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
        } else if c == 'r' && (next == Some('"') || next == Some('#')) && is_raw_string_start(&b, i)
        {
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
            let is_char = matches!(
                (next, b.get(i + 2)),
                (Some('\\'), _) | (Some(_), Some('\''))
            );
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

/// The production part of a file: everything before its trailing `#[cfg(test)] mod`.
fn production(code: String) -> String {
    match code.find("\n#[cfg(test)]\nmod ") {
        Some(at) => code[..at].to_string(),
        None => code,
    }
}

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Offsets of `name` followed by `(` (a whole identifier), split into definitions (`fn name(`) and calls.
fn occurrences(code: &str, name: &str) -> (Vec<usize>, Vec<usize>) {
    let needle = format!("{name}(");
    let (mut defs, mut calls) = (Vec::new(), Vec::new());
    let mut from = 0;
    while let Some(at) = code[from..].find(&needle) {
        let start = from + at;
        from = start + needle.len();
        let before = &code[..start];
        if before.chars().next_back().is_some_and(is_ident) {
            continue;
        }
        if before.trim_end().ends_with("fn") && before.ends_with(' ') {
            defs.push(start);
        } else {
            calls.push(start);
        }
    }
    (defs, calls)
}

/// The byte range of the body of `fn name` (from its opening brace to the matching close), by brace balancing.
fn fn_body(code: &str, name: &str) -> Option<(usize, usize)> {
    let mut start = None;
    for needle in [format!("fn {name}("), format!("fn {name}<")] {
        let mut from = 0;
        while let Some(at) = code[from..].find(&needle) {
            let s = from + at;
            from = s + needle.len();
            if !code[..s].chars().next_back().is_some_and(is_ident) {
                start = Some(start.map_or(s, |k: usize| k.min(s)));
                break;
            }
        }
    }
    let start = start?;
    let open = start + code[start..].find('{')?;
    let mut depth = 0usize;
    for (i, ch) in code[open..].char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some((open, open + i));
                }
            }
            _ => {}
        }
    }
    None
}

/// Why `finish_call`'s body (blanked) does not re-apply the modified note in the right places; empty when it does.
fn finish_call_violations(code: &str) -> Vec<String> {
    let Some((a, b)) = fn_body(code, "finish_call") else {
        return vec!["fn finish_call not found".into()];
    };
    let body = &code[a..=b];
    let (_, notes) = occurrences(body, "prepend_modified_note");
    if notes.len() != 2 {
        return vec![format!(
            "finish_call has {} prepend_modified_note( calls, expected 2",
            notes.len()
        )];
    }
    let mut out = Vec::new();
    let first_of = |name: &str| occurrences(body, name).1.first().copied();
    match first_of("run_tool_result_hooks") {
        Some(at) if notes[0] < at => {}
        _ => out.push("the first note is not before run_tool_result_hooks(".into()),
    }
    for name in ["apply_verdict", "withheld_value"] {
        match first_of(name) {
            Some(at) if notes[1] > at => {}
            _ => out.push(format!("the second note is not after {name}(")),
        }
    }
    out
}

fn turn_mod() -> String {
    let p = src_root().join("turn/mod.rs");
    production(strip(&std::fs::read_to_string(p).unwrap()))
}

#[test]
fn finish_call_applies_the_note_again_after_the_final_result() {
    let v = finish_call_violations(&turn_mod());
    assert!(v.is_empty(), "{v:?}");
}

#[test]
fn the_finish_call_scan_has_positive_controls() {
    let both = "fn finish_call() { prepend_modified_note(&mut r, by); run_tool_result_hooks(); let r = apply_verdict(r, v); \
                if w { r = withheld_value(); } prepend_modified_note(&mut r, by); }";
    assert!(finish_call_violations(&strip(both)).is_empty());
    let early_only = "fn finish_call() { prepend_modified_note(&mut r, by); run_tool_result_hooks(); let r = apply_verdict(r, v); \
                      if w { r = withheld_value(); } }";
    assert!(!finish_call_violations(&strip(early_only)).is_empty());
    let moved = "fn finish_call() { prepend_modified_note(&mut r, by); run_tool_result_hooks(); \
                 prepend_modified_note(&mut r, by); let r = apply_verdict(r, v); if w { r = withheld_value(); } }";
    assert!(!finish_call_violations(&strip(moved)).is_empty());
}

fn hooks_rs() -> String {
    let p = src_root().join("turn/hooks.rs");
    production(strip(&std::fs::read_to_string(p).unwrap()))
}

/// Why the body of `fn name` (blanked) does not run its second pass in order; empty when it does. `phase` is the guard phase function
/// of the second pass (the last of `phase_calls` calls of it), `audit` the first pass's row writer and `digest` the digest writer.
fn second_pass_violations(
    code: &str,
    name: &str,
    phase: &str,
    phase_calls: usize,
    audit: &str,
    digest: &str,
) -> Vec<String> {
    let Some((a, b)) = fn_body(code, name) else {
        return vec![format!("fn {name} not found")];
    };
    let body = &code[a..=b];
    let mut out = Vec::new();
    let Some(rewritten) = body.find("ToolCallVerdict::Rewritten") else {
        return vec![format!("{name} has no ToolCallVerdict::Rewritten let-else")];
    };
    let phases = occurrences(body, phase).1;
    if phases.len() != phase_calls {
        return vec![format!(
            "{name} has {} {phase}( calls, expected {phase_calls}",
            phases.len()
        )];
    }
    let second = *phases.last().unwrap();
    if second < rewritten {
        out.push(format!(
            "the second {phase}( call is before the Rewritten let-else"
        ));
    }
    if phase_calls == 2 && phases[0] > rewritten {
        out.push(format!(
            "the first {phase}( call is after the Rewritten let-else"
        ));
    }
    let judged = occurrences(body, "combine_rejudge").1;
    if judged.is_empty() || judged.iter().any(|at| *at < rewritten) {
        out.push("combine_rejudge( is missing or comes before the Rewritten let-else".to_string());
    }
    if judged.iter().any(|at| *at < second) {
        out.push("combine_rejudge( comes before the second guard phase".to_string());
    }
    let first_audit = occurrences(body, audit).1.first().copied();
    let digest_at = occurrences(body, digest).1.first().copied();
    match (first_audit, digest_at) {
        (Some(f), Some(d)) if f < d && d < second => {}
        (Some(_), Some(d)) if d >= second => {
            out.push(format!("{digest}( is not before the second guard phase"))
        }
        (Some(_), Some(_)) => out.push(format!("{audit}( does not come before {digest}(")),
        _ => out.push(format!("{audit}( or {digest}( not found")),
    }
    out
}

fn turn_violations(code: &str) -> Vec<String> {
    second_pass_violations(
        code,
        "run_tool_call_hooks",
        "run_phase_skipping",
        1,
        "write_guard_audits",
        "write_digest_audit",
    )
}

fn gateway_violations(code: &str) -> Vec<String> {
    second_pass_violations(
        code,
        "run_gateway_tool_call_hooks",
        "run_phase_in",
        2,
        "write_guard_audits_in_run",
        "write_digest_audit_in",
    )
}

#[test]
fn the_turn_path_runs_the_second_pass_after_the_digest_and_only_for_a_rewrite() {
    let v = turn_violations(&hooks_rs());
    assert!(v.is_empty(), "{v:?}");
}

#[test]
fn the_gateway_path_runs_the_second_pass_after_the_digest_and_only_for_a_rewrite() {
    let v = gateway_violations(&hooks_rs());
    assert!(v.is_empty(), "{v:?}");
}

#[test]
fn the_second_pass_scans_have_positive_controls() {
    let turn = "fn run_tool_call_hooks() { run_phase(); write_guard_audits(); let ToolCallVerdict::Rewritten { a, by } = &o.verdict else { return o }; \
                write_digest_audit(); run_phase_skipping(); combine_rejudge(); }";
    assert!(turn_violations(&strip(turn)).is_empty());
    let digest_late = "fn run_tool_call_hooks() { run_phase(); write_guard_audits(); let ToolCallVerdict::Rewritten { a, by } = &o.verdict else { return o }; \
                       run_phase_skipping(); write_digest_audit(); combine_rejudge(); }";
    assert!(!turn_violations(&strip(digest_late)).is_empty());
    let digest_early = "fn run_tool_call_hooks() { run_phase(); write_digest_audit(); write_guard_audits(); let ToolCallVerdict::Rewritten { a, by } = &o.verdict else { return o }; \
                        run_phase_skipping(); combine_rejudge(); }";
    assert!(!turn_violations(&strip(digest_early)).is_empty());
    let for_every_verdict = "fn run_tool_call_hooks() { run_phase(); write_guard_audits(); write_digest_audit(); run_phase_skipping(); combine_rejudge(); \
                             let ToolCallVerdict::Rewritten { a, by } = &o.verdict else { return o }; }";
    assert!(!turn_violations(&strip(for_every_verdict)).is_empty());
    let judged_first = "fn run_tool_call_hooks() { run_phase(); write_guard_audits(); let ToolCallVerdict::Rewritten { a, by } = &o.verdict else { return o }; \
                        write_digest_audit(); combine_rejudge(); run_phase_skipping(); }";
    assert!(!turn_violations(&strip(judged_first)).is_empty());

    let gateway = "fn run_gateway_tool_call_hooks() { run_phase_in(); write_guard_audits_in_run(); \
                   let ToolCallVerdict::Rewritten { a, by } = &o.verdict else { return o }; write_digest_audit_in(); run_phase_in(); combine_rejudge(); }";
    assert!(gateway_violations(&strip(gateway)).is_empty());
    let both_before = "fn run_gateway_tool_call_hooks() { run_phase_in(); run_phase_in(); write_guard_audits_in_run(); \
                       let ToolCallVerdict::Rewritten { a, by } = &o.verdict else { return o }; write_digest_audit_in(); combine_rejudge(); }";
    assert!(!gateway_violations(&strip(both_before)).is_empty());
    let digest_late = "fn run_gateway_tool_call_hooks() { run_phase_in(); write_guard_audits_in_run(); \
                       let ToolCallVerdict::Rewritten { a, by } = &o.verdict else { return o }; run_phase_in(); write_digest_audit_in(); combine_rejudge(); }";
    assert!(!gateway_violations(&strip(digest_late)).is_empty());
}

/// Every `.rs` file under `dir`, recursively.
fn rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            rs_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

/// The files (relative to `src`) whose production code calls `name(`.
fn callers_of(name: &str) -> Vec<String> {
    let mut files = Vec::new();
    rs_files(&src_root(), &mut files);
    let mut out: Vec<String> = files
        .iter()
        .filter(|p| {
            !occurrences(
                &production(strip(&std::fs::read_to_string(p).unwrap())),
                name,
            )
            .1
            .is_empty()
        })
        .map(|p| {
            p.strip_prefix(src_root())
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/")
        })
        .collect();
    out.sort();
    out
}

#[test]
fn only_hooks_rs_writes_the_digest_row() {
    assert_eq!(
        callers_of("insert_guard_digest_audit"),
        vec!["turn/hooks.rs".to_string()]
    );
    // positive control: the scan does see a caller of a function that has one
    assert_eq!(
        callers_of("insert_guard_audit_in_run"),
        vec!["turn/hooks.rs".to_string()]
    );
}

//! Source scans for the guard-rewrite pass. In `finish_call` the note naming the rewriting guard is applied twice: before the result
//! guards run, and again after the result verdict and the withheld override, so a replaced or withheld result still leads with it.
//! Comments and string literals are blanked and test modules are cut first.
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

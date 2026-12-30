//! Source scans that pin every tool dispatch site (docs/specs/2026-12-26-v2-guard-coverage.md). In the turn loop a tool is dispatched
//! only from the `execute_with(` closures of `execute_call` and `execute_external` (which run it only for an admitted call); in the
//! gateway the capability is dialled only by `dial_call`, after `guard_phase`. Comments and string literals are blanked and test
//! modules are cut first, so a mention in a doc or a test never counts.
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

struct File {
    rel: String,
    code: String,
}

/// The production part of a file: everything before its trailing `#[cfg(test)] mod`.
fn production(code: String) -> String {
    match code.find("\n#[cfg(test)]\nmod ") {
        Some(at) => code[..at].to_string(),
        None => code,
    }
}

fn files() -> Vec<File> {
    let root = src_root();
    let mut all = Vec::new();
    rust_files(&root, &mut all);
    assert!(all.len() > 50, "the scan found only {} files", all.len());
    all.into_iter()
        .map(|p| File {
            rel: p
                .strip_prefix(&root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/"),
            code: production(strip(&std::fs::read_to_string(&p).unwrap())),
        })
        .collect()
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

fn line_of(code: &str, offset: usize) -> usize {
    code[..offset].matches('\n').count() + 1
}

fn inside(range: Option<(usize, usize)>, offset: usize) -> bool {
    range.is_some_and(|(a, b)| a <= offset && offset <= b)
}

/// Every non-test call of `name(` in `files` as `(file, offset)`, and the number of definitions.
fn calls_of(files: &[File], name: &str) -> (Vec<(String, usize)>, usize) {
    let (mut calls, mut defs) = (Vec::new(), 0);
    for f in files {
        let (d, c) = occurrences(&f.code, name);
        defs += d.len();
        calls.extend(c.into_iter().map(|o| (f.rel.clone(), o)));
    }
    (calls, defs)
}

fn describe(files: &[File], rel: &str, offset: usize) -> String {
    let f = files.iter().find(|f| f.rel == rel).unwrap();
    format!("{rel}:{}", line_of(&f.code, offset))
}

/// The calls of `name` that are not inside one of the allowed `(file, function)` bodies, and a count check on the total.
fn stray_calls(files: &[File], name: &str, allowed: &[(&str, &str)]) -> Vec<String> {
    let (calls, defs) = calls_of(files, name);
    let mut out = Vec::new();
    if defs != 1 {
        out.push(format!("{name} has {defs} definitions, expected 1"));
    }
    if calls.len() != allowed.len() {
        out.push(format!(
            "{name} has {} calls, expected {}",
            calls.len(),
            allowed.len()
        ));
    }
    for (rel, offset) in &calls {
        let ok = allowed.iter().any(|(file, func)| {
            file == rel
                && files
                    .iter()
                    .find(|f| &f.rel == rel)
                    .is_some_and(|f| inside(fn_body(&f.code, func), *offset))
        });
        if !ok {
            out.push(format!(
                "{name} called outside {allowed:?}: {}",
                describe(files, rel, *offset)
            ));
        }
    }
    out
}

/// A call at `offset` of `func` must sit inside the argument list of the nearest preceding `execute_with(`.
fn closure_violations(files: &[File], rel: &str, func: &str, name: &str) -> Vec<String> {
    let Some(f) = files.iter().find(|f| f.rel == rel) else {
        return vec![format!("{rel} not found")];
    };
    let Some((a, b)) = fn_body(&f.code, func) else {
        return vec![format!("fn {func} not found in {rel}")];
    };
    let (_, calls) = occurrences(&f.code[a..=b], name);
    let mut out = Vec::new();
    if calls.len() != 1 {
        out.push(format!(
            "{func} calls {name} {} times, expected 1",
            calls.len()
        ));
    }
    for c in calls {
        let call = a + c;
        let Some(open) = f.code[a..call]
            .rfind("execute_with(")
            .map(|o| a + o + "execute_with".len())
        else {
            out.push(format!(
                "{rel}:{}: {name} is not preceded by execute_with( in {func}",
                line_of(&f.code, call)
            ));
            continue;
        };
        let mut depth = 0usize;
        let mut close = None;
        for (i, ch) in f.code[open..].char_indices() {
            match ch {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        close = Some(open + i);
                        break;
                    }
                }
                _ => {}
            }
        }
        if !close.is_some_and(|close| call < close) {
            out.push(format!(
                "{rel}:{}: {name} is outside the execute_with( closure in {func}",
                line_of(&f.code, call)
            ));
        }
    }
    out
}

/// In `execute_with`, the dispatch and the `dispatched` flag live only in the `Admitted` arm.
fn execute_with_violations(files: &[File]) -> Vec<String> {
    let Some(f) = files.iter().find(|f| f.rel == "turn/mod.rs") else {
        return vec!["turn/mod.rs not found".into()];
    };
    let Some((a, b)) = fn_body(&f.code, "execute_with") else {
        return vec!["fn execute_with not found".into()];
    };
    let body = &f.code[a..=b];
    let mut out = Vec::new();
    let arm = |name: &str| {
        body.find(&format!("Prepared::{name} {{"))
            .or_else(|| body.find(&format!("Prepared::{name}")))
    };
    let (Some(admitted), Some(refused)) = (arm("Admitted"), arm("Refused")) else {
        return vec!["the Admitted or Refused arm is missing".into()];
    };
    if admitted >= refused {
        out.push("the Admitted arm does not come first".into());
    }
    let admitted_arm = &body[admitted..refused.max(admitted)];
    let rest = &body[refused.max(admitted)..];
    let needle = "dispatched.store(true";
    if count(admitted_arm, needle) != 1 {
        out.push(format!(
            "the Admitted arm holds `{needle}` {} times, expected 1",
            count(admitted_arm, needle)
        ));
    }
    if rest.contains(needle) {
        out.push(format!("`{needle}` appears outside the Admitted arm"));
    }
    let (_, in_admitted) = occurrences(admitted_arm, "dispatch");
    let (_, in_rest) = occurrences(rest, "dispatch");
    if in_admitted.len() != 1 {
        out.push(format!(
            "the Admitted arm invokes dispatch( {} times, expected 1",
            in_admitted.len()
        ));
    }
    if !in_rest.is_empty() {
        out.push("dispatch( is invoked outside the Admitted arm".into());
    }
    for other in ["Failed", "Skipped", "Parked"] {
        match arm(other) {
            Some(at) if at > refused => {}
            _ => out.push(format!("the {other} arm is missing or precedes Refused")),
        }
    }
    out
}

fn count(code: &str, needle: &str) -> usize {
    code.matches(needle).count()
}

/// In the gateway's `after_charge`, `guard_phase(` comes before `dial_call(`.
fn guard_order_violations(files: &[File]) -> Vec<String> {
    let Some(f) = files.iter().find(|f| f.rel == "gateway/mcp.rs") else {
        return vec!["gateway/mcp.rs not found".into()];
    };
    let Some((a, b)) = fn_body(&f.code, "after_charge") else {
        return vec!["fn after_charge not found".into()];
    };
    let body = &f.code[a..=b];
    let (_, guards) = occurrences(body, "guard_phase");
    let (_, dials) = occurrences(body, "dial_call");
    if guards.len() != 1 || dials.len() != 1 {
        return vec![format!(
            "after_charge has {} guard_phase( and {} dial_call( calls, expected 1 each",
            guards.len(),
            dials.len()
        )];
    }
    if guards[0] < dials[0] {
        Vec::new()
    } else {
        vec!["dial_call( comes before guard_phase( in after_charge".into()]
    }
}

fn gateway_only(files: Vec<File>) -> Vec<File> {
    files
        .into_iter()
        .filter(|f| f.rel.starts_with("gateway/"))
        .collect()
}

/// The raw client calls inside `gateway/` that are not in `fn dial_call`.
fn raw_call_violations(gateway: &[File]) -> Vec<String> {
    let mut out = Vec::new();
    for f in gateway {
        for name in [
            "call_tool_with_timeout",
            "call_tool_at",
            "call_tool",
            "call_tool_with_meta",
        ] {
            let (_, calls) = occurrences(&f.code, name);
            for c in calls {
                if !inside(fn_body(&f.code, "dial_call"), c) {
                    out.push(format!(
                        "{}:{}: {name}( outside dial_call",
                        f.rel,
                        line_of(&f.code, c)
                    ));
                }
            }
        }
    }
    out
}

fn fake(rel: &str, src: &str) -> File {
    File {
        rel: rel.into(),
        code: production(strip(src)),
    }
}

#[test]
fn source_scan_blanking_keeps_offsets_and_hides_comments_and_strings() {
    let src = "fn a() { // dispatch_tool_call(x)\n let s = \"dispatch_tool_call(\"; /* dial_call( */ dispatch_tool_call(1); }\n#[cfg(test)]\nmod tests { fn t() { dispatch_tool_call(2); } }\n";
    let code = production(strip(src));
    assert_eq!(
        code.len() + src[src.find("\n#[cfg(test)]").unwrap()..].len(),
        src.len(),
        "blanking keeps offsets"
    );
    let (_, calls) = occurrences(&code, "dispatch_tool_call");
    assert_eq!(calls.len(), 1, "{code}");
    assert!(occurrences(&code, "dial_call").1.is_empty());
}

#[test]
fn source_scan_dispatch_tool_call_has_one_caller() {
    let all = files();
    let found = stray_calls(
        &all,
        "dispatch_tool_call",
        &[("turn/mod.rs", "execute_call")],
    );
    assert!(found.is_empty(), "{}", found.join("\n"));
    // Positive controls: a second caller, in another function and in another file, is reported.
    let src = "async fn dispatch_tool_call() {}\nasync fn execute_call() { execute_with(a, |x| async { dispatch_tool_call(x) }) }\n";
    let clean = [fake("turn/mod.rs", src)];
    assert!(stray_calls(
        &clean,
        "dispatch_tool_call",
        &[("turn/mod.rs", "execute_call")]
    )
    .is_empty());
    let two = [fake(
        "turn/mod.rs",
        &format!("{src}async fn other() {{ dispatch_tool_call(y) }}"),
    )];
    assert_eq!(
        stray_calls(
            &two,
            "dispatch_tool_call",
            &[("turn/mod.rs", "execute_call")]
        )
        .len(),
        2,
        "count and location"
    );
    let elsewhere = [
        fake("turn/mod.rs", src),
        fake("task/x.rs", "fn f() { dispatch_tool_call(y) }"),
    ];
    assert!(!stray_calls(
        &elsewhere,
        "dispatch_tool_call",
        &[("turn/mod.rs", "execute_call")]
    )
    .is_empty());
}

#[test]
fn source_scan_dispatch_external_has_exactly_two_callers() {
    let all = files();
    let allowed = [
        ("turn/mod.rs", "execute_external"),
        ("turn/mod.rs", "dispatch_tool_call"),
    ];
    let found = stray_calls(&all, "dispatch_external_tool_call", &allowed);
    assert!(found.is_empty(), "{}", found.join("\n"));
    let src = "async fn dispatch_external_tool_call() {}\nasync fn execute_external() { execute_with(a, |x| async { dispatch_external_tool_call(x) }) }\nasync fn dispatch_tool_call() { dispatch_external_tool_call(1) }\n";
    assert!(stray_calls(
        &[fake("turn/mod.rs", src)],
        "dispatch_external_tool_call",
        &allowed
    )
    .is_empty());
    let third = [fake(
        "turn/mod.rs",
        &format!("{src}async fn sneaky() {{ dispatch_external_tool_call(2) }}"),
    )];
    assert!(!stray_calls(&third, "dispatch_external_tool_call", &allowed).is_empty());
    let other_file = [
        fake("turn/mod.rs", src),
        fake("turn/x.rs", "fn f() { dispatch_external_tool_call(2) }"),
    ];
    assert!(!stray_calls(&other_file, "dispatch_external_tool_call", &allowed).is_empty());
}

#[test]
fn source_scan_dispatch_calls_sit_inside_execute_with_closures() {
    let all = files();
    let mut found = closure_violations(&all, "turn/mod.rs", "execute_call", "dispatch_tool_call");
    found.extend(closure_violations(
        &all,
        "turn/mod.rs",
        "execute_external",
        "dispatch_external_tool_call",
    ));
    assert!(found.is_empty(), "{}", found.join("\n"));
    // Positive controls: inside passes; before the closure and after it are reported.
    let ok = [fake("turn/mod.rs", "async fn f() { execute_with(e, p, d, |t| async move { dispatch_tool_call(t).await }).await }")];
    assert!(closure_violations(&ok, "turn/mod.rs", "f", "dispatch_tool_call").is_empty());
    let outside = [fake("turn/mod.rs", "async fn f() { execute_with(e, p, d, |t| async move { 1 }).await; dispatch_tool_call(t).await }")];
    assert_eq!(
        closure_violations(&outside, "turn/mod.rs", "f", "dispatch_tool_call").len(),
        1
    );
    let none = [fake(
        "turn/mod.rs",
        "async fn f() { dispatch_tool_call(t).await }",
    )];
    assert_eq!(
        closure_violations(&none, "turn/mod.rs", "f", "dispatch_tool_call").len(),
        1
    );
}

#[test]
fn source_scan_execute_with_dispatches_only_admitted_calls() {
    let all = files();
    let found = execute_with_violations(&all);
    assert!(found.is_empty(), "{}", found.join("\n"));
    let good = "async fn execute_with() { match p { Prepared::Admitted { a } => { dispatched.store(true, o); dispatch(t).await } Prepared::Refused { c } => { 1 } Prepared::Failed { c } => 2, Prepared::Skipped { c } => 3, Prepared::Parked { .. } => 4 } }";
    assert!(execute_with_violations(&[fake("turn/mod.rs", good)]).is_empty());
    let bad_dispatch = good.replace("=> { 1 }", "=> { dispatch(t).await }");
    assert!(!execute_with_violations(&[fake("turn/mod.rs", &bad_dispatch)]).is_empty());
    let bad_flag = good.replace("=> 2,", "=> { dispatched.store(true, o); 2 }");
    assert!(!execute_with_violations(&[fake("turn/mod.rs", &bad_flag)]).is_empty());
}

#[test]
fn source_scan_gateway_guards_run_before_the_dial() {
    let all = files();
    let found = guard_order_violations(&all);
    assert!(found.is_empty(), "{}", found.join("\n"));
    let good = "async fn after_charge() { guard_phase(a).await?; dial_call(b).await }";
    assert!(guard_order_violations(&[fake("gateway/mcp.rs", good)]).is_empty());
    let swapped = "async fn after_charge() { dial_call(b).await; guard_phase(a).await? }";
    assert_eq!(
        guard_order_violations(&[fake("gateway/mcp.rs", swapped)]).len(),
        1
    );
}

#[test]
fn source_scan_gateway_dial_has_one_caller_and_guard_phase_one() {
    let gateway = gateway_only(files());
    let found = stray_calls(&gateway, "dial_call", &[("gateway/mcp.rs", "after_charge")]);
    assert!(found.is_empty(), "{}", found.join("\n"));
    let found = stray_calls(
        &gateway,
        "guard_phase",
        &[("gateway/mcp.rs", "after_charge")],
    );
    assert!(found.is_empty(), "{}", found.join("\n"));
    let src = "async fn dial_call() {}\nasync fn guard_phase() {}\nasync fn after_charge() { guard_phase(1); dial_call(2) }\n";
    let extra = [fake(
        "gateway/mcp.rs",
        &format!("{src}async fn other() {{ dial_call(3) }}"),
    )];
    assert!(!stray_calls(&extra, "dial_call", &[("gateway/mcp.rs", "after_charge")]).is_empty());
    let extra = [
        fake("gateway/mcp.rs", src),
        fake("gateway/x.rs", "fn f() { guard_phase(3) }"),
    ];
    assert!(!stray_calls(&extra, "guard_phase", &[("gateway/mcp.rs", "after_charge")]).is_empty());
}

#[test]
fn source_scan_raw_capability_calls_in_the_gateway_are_inside_dial_call() {
    let gateway = gateway_only(files());
    assert!(
        gateway.len() > 5,
        "the scan found {} gateway files",
        gateway.len()
    );
    let found = raw_call_violations(&gateway);
    assert!(found.is_empty(), "{}", found.join("\n"));
    // Positive control: the real dial_call does call them (the scan can see the calls), and a call in another function is reported.
    let mcp = gateway.iter().find(|f| f.rel == "gateway/mcp.rs").unwrap();
    assert!(
        occurrences(&mcp.code, "call_tool_with_timeout").1.len()
            + occurrences(&mcp.code, "call_tool_at").1.len()
            >= 2
    );
    let bad = [fake(
        "gateway/mcp.rs",
        "async fn dial_call() { c.call_tool_at(a) }\nasync fn other() { c.call_tool_at(b) }",
    )];
    assert_eq!(raw_call_violations(&bad).len(), 1);
    let bad = [fake(
        "gateway/hooks.rs",
        "async fn f() { c.call_tool_with_timeout(a) }",
    )];
    assert_eq!(raw_call_violations(&bad).len(), 1);
}

/// The nested result guards: in the gateway's `after_charge`, exactly one `dial_call(` and after it exactly one
/// `result_guard_phase(`; `result_guard_phase` has no other caller, and `run_gateway_tool_result_hooks(` (defined outside the
/// gateway) is called inside `gateway/` exactly once, from `result_guard_phase`.
fn result_guard_violations(gateway: &[File]) -> Vec<String> {
    let mut out = Vec::new();
    let Some(f) = gateway.iter().find(|f| f.rel == "gateway/mcp.rs") else {
        return vec!["gateway/mcp.rs not found".into()];
    };
    match fn_body(&f.code, "after_charge") {
        None => out.push("fn after_charge not found".into()),
        Some((a, b)) => {
            let body = &f.code[a..=b];
            let (_, dials) = occurrences(body, "dial_call");
            let (_, phases) = occurrences(body, "result_guard_phase");
            if dials.len() != 1 || phases.len() != 1 {
                out.push(format!(
                    "after_charge has {} dial_call( and {} result_guard_phase( calls, expected 1 each",
                    dials.len(),
                    phases.len()
                ));
            } else if phases[0] < dials[0] {
                out.push("result_guard_phase( comes before dial_call( in after_charge".into());
            }
        }
    }
    out.extend(stray_calls(
        gateway,
        "result_guard_phase",
        &[("gateway/mcp.rs", "after_charge")],
    ));
    let mut hook_calls = 0;
    for f in gateway {
        let (_, calls) = occurrences(&f.code, "run_gateway_tool_result_hooks");
        for c in calls {
            hook_calls += 1;
            if !(f.rel == "gateway/mcp.rs" && inside(fn_body(&f.code, "result_guard_phase"), c)) {
                out.push(format!(
                    "{}:{}: run_gateway_tool_result_hooks( outside result_guard_phase",
                    f.rel,
                    line_of(&f.code, c)
                ));
            }
        }
    }
    if hook_calls != 1 {
        out.push(format!(
            "run_gateway_tool_result_hooks has {hook_calls} calls in gateway/, expected 1"
        ));
    }
    out
}

#[test]
fn source_scan_gateway_result_guards_run_after_the_dial_and_have_one_caller() {
    let gateway = gateway_only(files());
    let found = result_guard_violations(&gateway);
    assert!(found.is_empty(), "{}", found.join("\n"));
    let src = "async fn dial_call() {}\nasync fn result_guard_phase() { hooks::run_gateway_tool_result_hooks(e) }\nasync fn after_charge() { let d = dial_call(1).await?; result_guard_phase(d).await }\n";
    assert!(result_guard_violations(&[fake("gateway/mcp.rs", src)]).is_empty());
    // positive controls: the order swapped, a stray phase call, a stray hook call in another gateway file
    let swapped = src.replace(
        "let d = dial_call(1).await?; result_guard_phase(d).await",
        "result_guard_phase(d).await; dial_call(1).await",
    );
    assert_eq!(
        result_guard_violations(&[fake("gateway/mcp.rs", &swapped)]),
        vec!["result_guard_phase( comes before dial_call( in after_charge".to_string()]
    );
    let stray = format!("{src}async fn other() {{ result_guard_phase(3) }}\n");
    assert!(!result_guard_violations(&[fake("gateway/mcp.rs", &stray)]).is_empty());
    let elsewhere = [
        fake("gateway/mcp.rs", src),
        fake(
            "gateway/x.rs",
            "fn f() { hooks::run_gateway_tool_result_hooks(e) }",
        ),
    ];
    assert_eq!(result_guard_violations(&elsewhere).len(), 2);
}

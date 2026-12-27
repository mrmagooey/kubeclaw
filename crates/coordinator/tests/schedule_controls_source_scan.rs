//! Source scans for the schedule controls: production code creates schedules only through the capped function.

use std::path::{Path, PathBuf};

/// Every `.rs` file under `dir`.
fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// The code of a source file without its `#[cfg(test)] mod .. { .. }` blocks. A `#[cfg(test)]` on any other
/// item (a field, a function) leaves the code after it in the scan, so an early test-only item hides nothing.
fn production_code(src: &str) -> String {
    let lines: Vec<&str> = src.lines().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < lines.len() {
        if lines[i].trim() != "#[cfg(test)]" {
            out.push_str(lines[i]);
            out.push('\n');
            i += 1;
            continue;
        }
        let item = lines.get(i + 1).map_or("", |l| l.trim_start());
        let is_mod = item.starts_with("mod ")
            || item.starts_with("pub mod ")
            || item.starts_with("pub(crate) mod ");
        if !is_mod {
            i += 1;
            continue;
        }
        // Skip the attribute and the module: to its `;`, or to the brace that closes its block.
        let mut depth = 0i32;
        let mut opened = false;
        i += 1;
        while i < lines.len() {
            let line = lines[i];
            i += 1;
            if !opened && depth == 0 && line.trim_end().ends_with(';') {
                break;
            }
            depth += line.matches('{').count() as i32 - line.matches('}').count() as i32;
            opened |= line.contains('{');
            if opened && depth <= 0 {
                break;
            }
        }
    }
    out
}

/// True when the source calls the uncapped creation function (the capped one is a different identifier).
fn calls_uncapped_create(code: &str) -> bool {
    code.lines().any(|l| {
        let l = l.trim_start();
        !l.starts_with("//") && l.contains("create_schedule(")
    })
}

#[test]
fn production_code_creates_schedules_only_through_the_capped_function() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = Vec::new();
    for krate in ["coordinator/src", "store/src"] {
        rust_files(&root.join(krate), &mut files);
    }
    assert!(files.len() > 50, "the scan sees the sources");
    let offenders: Vec<String> = files
        .iter()
        .filter(|f| !f.ends_with("store/src/schedule.rs"))
        .filter(|f| calls_uncapped_create(&production_code(&std::fs::read_to_string(f).unwrap())))
        .map(|f| f.display().to_string())
        .collect();
    assert!(
        offenders.is_empty(),
        "uncapped schedule creation in production code: {offenders:?}"
    );
}

#[test]
fn the_scan_flags_a_synthetic_uncapped_call_and_passes_the_capped_one() {
    assert!(calls_uncapped_create(
        "let id = kubeclaw_store::schedule::create_schedule(pool, p).await?;"
    ));
    assert!(!calls_uncapped_create(
        "let id = kubeclaw_store::schedule::create_schedule_capped(pool, p).await?;"
    ));
    assert!(!calls_uncapped_create(
        "// create_schedule( is fixture-only"
    ));
    assert!(!calls_uncapped_create("fn x() {}\n"));
}

#[test]
fn production_code_drops_test_modules_but_keeps_code_after_an_early_test_item() {
    let src = "struct S {\n    #[cfg(test)]\n    f: u8,\n}\nfn a() { create_schedule(p); }\n\
               #[cfg(test)]\nmod tests {\n    fn t() { create_schedule(p); }\n}\n";
    let code = production_code(src);
    assert!(
        code.contains("fn a()"),
        "code after an early test-only field stays: {code}"
    );
    assert!(
        !code.contains("fn t()"),
        "the test module is dropped: {code}"
    );
    assert!(calls_uncapped_create(&code));
    assert!(!calls_uncapped_create(&production_code(
        "#[cfg(test)]\nmod tests;\nfn b() {}\n#[cfg(test)]\nmod t2 {\n fn x() { create_schedule(p); }\n}\n"
    )));
}

/// Lines of `code` (comments left out) that hand a schedule's raw payload to a turn: a `run_turn`/`run_turn_inner` line naming a payload
/// without `framed_payload`, or a `view.payload` read outside a `framed_payload(..)` call.
fn passes_a_raw_payload(code: &str) -> Vec<String> {
    code.lines()
        .map(str::trim_start)
        .filter(|l| !l.starts_with("//"))
        .filter(|l| !l.contains("framed_payload"))
        .filter(|l| {
            ((l.contains("run_turn(") || l.contains("run_turn_inner(")) && l.contains("payload"))
                || l.contains("view.payload")
        })
        .map(str::to_string)
        .collect()
}

#[test]
fn a_schedules_payload_reaches_a_turn_only_through_framed_payload() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let read = |p: &str| production_code(&std::fs::read_to_string(root.join(p)).unwrap());
    // The two fire sites call it.
    assert!(read("schedule/mod.rs").contains("run_turn(deps, ctx, Some(framed_payload(&payload))"));
    assert!(read("turn/resume.rs").contains("framed_payload(&view.payload)"));
    // No production file passes a raw payload to a turn, and the function is called nowhere else.
    let mut files = Vec::new();
    rust_files(&root, &mut files);
    let mut raw = Vec::new();
    let mut callers = Vec::new();
    for f in &files {
        let code = production_code(&std::fs::read_to_string(f).unwrap());
        raw.extend(
            passes_a_raw_payload(&code)
                .into_iter()
                .map(|l| format!("{}: {l}", f.display())),
        );
        if code.contains("framed_payload(")
            && !f.ends_with("schedule/mod.rs")
            && !f.ends_with("turn/resume.rs")
        {
            callers.push(f.display().to_string());
        }
    }
    assert!(
        raw.is_empty(),
        "a raw schedule payload reaches a turn: {raw:?}"
    );
    assert!(
        callers.is_empty(),
        "framed_payload is called outside the two fire sites: {callers:?}"
    );
    // Positive control: the scan flags a raw call.
    assert!(
        !passes_a_raw_payload("crate::turn::run_turn(deps, ctx, Some(payload), Vec::new())")
            .is_empty()
    );
    assert!(
        !passes_a_raw_payload("(ResumeMode::Scratch, Some(view.payload), Vec::new())").is_empty()
    );
    assert!(passes_a_raw_payload("run_turn(d, c, Some(framed_payload(&payload)), v)").is_empty());
}

/// True when a built-in's source (an `impl BuiltinTool for ScheduleTurnBuiltin` block) overrides `offered_in`.
fn overrides_offered_in(code: &str) -> bool {
    let Some(start) = code.find("BuiltinTool for ScheduleTurnBuiltin") else {
        return false;
    };
    code[start..]
        .lines()
        .take_while(|l| !l.starts_with('}'))
        .any(|l| l.trim_start().starts_with("fn offered_in("))
}

#[test]
fn the_schedule_builtin_overrides_offered_in() {
    let src =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/schedule/mod.rs"))
            .unwrap();
    assert!(overrides_offered_in(&production_code(&src)));
    // Positive control: a built-in without the override is flagged.
    assert!(!overrides_offered_in(
        "impl crate::turn::tools::BuiltinTool for ScheduleTurnBuiltin {\n    fn name(&self) {}\n}\n"
    ));
}

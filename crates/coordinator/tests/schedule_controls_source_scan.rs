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

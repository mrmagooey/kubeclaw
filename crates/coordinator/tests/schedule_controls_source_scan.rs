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

/// The code of a source file without its `#[cfg(test)]` module.
fn production_code(src: &str) -> &str {
    src.split("#[cfg(test)]").next().unwrap()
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
        .filter(|f| calls_uncapped_create(production_code(&std::fs::read_to_string(f).unwrap())))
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

//! `docs/openapi.json` is the OpenAPI document of `admin::openapi::document()`, byte for byte (pretty-printed, one trailing newline).
//! Regenerate: `cargo test -p kubeclaw-coordinator --test docs_openapi regenerate -- --ignored` (the way `docs_error_codes.rs` prints its table).

use kubeclaw_coordinator::admin::openapi;

fn path() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/openapi.json")
}

fn rendered() -> String {
    let mut text = serde_json::to_string_pretty(openapi::document()).unwrap();
    text.push('\n');
    text
}

#[test]
fn the_checked_in_document_is_the_generated_one() {
    let on_disk = std::fs::read_to_string(path())
        .expect("docs/openapi.json is missing: regenerate it (see this file's header)");
    assert!(on_disk == rendered(), "docs/openapi.json differs from admin::openapi::document(): regenerate it (see this file's header)");
}

#[test]
#[ignore = "writes docs/openapi.json"]
fn regenerate() {
    std::fs::write(path(), rendered()).unwrap();
}

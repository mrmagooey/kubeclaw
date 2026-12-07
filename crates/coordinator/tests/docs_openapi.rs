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

fn read(rel: &str) -> String {
    std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(rel),
    )
    .unwrap_or_else(|e| panic!("{rel}: {e}"))
}

/// Convention 12 (owner decision O12): the compatibility statement exists, says what it must and is linked from where a reader starts.
#[test]
fn the_compatibility_statement_exists_and_is_linked() {
    let text = read("docs/API-COMPATIBILITY.md");
    for heading in [
        "## Before 0.1.0",
        "## What is stable: `/v1/*` from the 0.1.0 tag",
        "## What \"additive\" means, and what a client must tolerate",
        "## What is not covered",
        "## Deprecation",
        "## How a client detects what a server supports",
    ] {
        assert!(
            text.lines().any(|l| l == heading),
            "docs/API-COMPATIBILITY.md lacks the heading `{heading}`"
        );
    }
    // Statements a client could be harmed by if they went missing.
    let norm = text.split_whitespace().collect::<Vec<_>>().join(" ");
    for needle in [
        "`/admin/*`",
        "`deprecated: true`",
        "`features`",
        "`GET /v1/openapi.json`",
        "The `message` text of an error",
        "unknown value of an enumeration",
        "`main` before the 0.1.0 tag changed freely",
    ] {
        assert!(
            norm.contains(needle),
            "docs/API-COMPATIBILITY.md lacks `{needle}`"
        );
    }
    assert!(
        read("docs/ADMIN-API.md").contains("(API-COMPATIBILITY.md)"),
        "docs/ADMIN-API.md must link the statement"
    );
    assert!(
        read("README.md").contains("docs/API-COMPATIBILITY.md"),
        "README.md must list the statement"
    );
    let description = openapi::document()["info"]["description"].as_str().unwrap();
    assert!(
        description.contains("docs/API-COMPATIBILITY.md"),
        "the OpenAPI info.description must point at the statement"
    );
}

/// The statement's promise, per operation: every `/v1` operation is `stable`, every `/admin` one `may-change`, nothing else exists.
#[test]
fn every_operation_declares_its_stability() {
    let mut v1 = 0;
    let mut admin = 0;
    for (path, item) in openapi::document()["paths"].as_object().unwrap() {
        for (method, op) in item.as_object().unwrap() {
            let stability = op["x-kubeclaw-stability"].as_str().unwrap_or("");
            if path.starts_with("/v1/") {
                assert_eq!(stability, "stable", "{method} {path}");
                v1 += 1;
            } else if path.starts_with("/admin/") {
                assert_eq!(stability, "may-change", "{method} {path}");
                admin += 1;
            } else {
                assert_eq!(
                    stability, "may-change",
                    "{method} {path}: a probe is not part of the /v1 promise"
                );
            }
        }
    }
    assert!(v1 > 40 && admin > 100, "v1 {v1}, admin {admin}");
}

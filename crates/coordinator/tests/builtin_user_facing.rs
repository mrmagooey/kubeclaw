//! Source-scan guard (docs/specs/2026-10-30-v2-typed-tool-failures.md 4.7, R6): every error a built-in returns on purpose for
//! the model goes through `user_bail!` / `user_err!` (the `ToolError` marker). A new `anyhow::bail!` or `anyhow!` in one of these
//! files would silently turn a model-facing message into the opaque `internal error`; this test makes that a decision.
//! The allowlist is the internal errors that must stay unmarked.

/// The production part of a file: everything before its `#[cfg(test)]` test module (a `#[cfg(test)]` on a single item
/// earlier in the file does not end the scan).
fn code_part(src: &str) -> &str {
    src.split("#[cfg(test)]\nmod ").next().unwrap()
}

/// Every way an unmarked `anyhow::Error` is built: `anyhow::bail!`/`bail!` (not `user_bail!`), `anyhow!`, `ensure!`,
/// `Error::msg`, `format_err!`.
fn count(src: &str) -> usize {
    let c = code_part(src);
    let bail = c.matches("bail!(").count() - c.matches("user_bail!(").count();
    bail + c.matches("anyhow!(").count()
        + c.matches("ensure!(").count()
        + c.matches("Error::msg(").count()
        + c.matches("format_err!(").count()
}

#[test]
fn builtin_files_mark_every_model_facing_error() {
    let files: [(&str, &str, usize); 8] = [
        ("turn/read_message.rs", include_str!("../src/turn/read_message.rs"), 0),
        // the one internal error: "dispatched with the turn's media context" (a wiring bug, never for the model)
        ("turn/attachment_tools.rs", include_str!("../src/turn/attachment_tools.rs"), 1),
        ("task/tools.rs", include_str!("../src/task/tools.rs"), 0),
        // the one internal error: "schedule N vanished while firing" (the fire loop, not the tool)
        ("schedule/fire.rs", include_str!("../src/schedule/fire.rs"), 1),
        ("schedule/mod.rs", include_str!("../src/schedule/mod.rs"), 0),
        ("schedule/lifecycle.rs", include_str!("../src/schedule/lifecycle.rs"), 0),
        ("secrets/user_services.rs", include_str!("../src/secrets/user_services.rs"), 0),
        ("identity_link.rs", include_str!("../src/identity_link.rs"), 0),
    ];
    for (name, src, allowed) in files {
        assert_eq!(count(src), allowed, "{name}: unmarked anyhow errors (allowed {allowed}); use user_bail!/user_err! for model-facing text");
        if allowed == 0 {
            assert!(code_part(src).contains("user_bail!") || code_part(src).contains("user_err!"), "{name} uses the marker (positive control)");
        }
    }
}

#[test]
fn the_scan_counts_every_unmarked_form_and_ignores_the_marked_ones_and_the_test_module() {
    for unmarked in [
        "anyhow::bail!(X)",
        "bail!(X)",
        "anyhow::anyhow!(X)",
        "anyhow!(X)",
        "anyhow::ensure!(a, X)",
        "ensure!(a, X)",
        "anyhow::Error::msg(X)",
        "format_err!(X)",
    ] {
        assert_eq!(count(unmarked), 1, "{unmarked}");
    }
    assert_eq!(count("user_bail!(X); user_err!(X)"), 0);
    assert_eq!(count("fn a() {}\n#[cfg(test)]\nmod tests { anyhow::bail!(X) }"), 0, "the test module is cut");
    assert_eq!(count("#[cfg(test)]\nfn helper() {}\nanyhow::bail!(X)"), 1, "a cfg(test) item does not end the scan");
}

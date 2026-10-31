//! Source-scan guard (docs/specs/2026-10-30-v2-typed-tool-failures.md 4.7, R6): every error a built-in returns on purpose for
//! the model goes through `user_bail!` / `user_err!` (the `ToolError` marker). A new `anyhow::bail!` or `anyhow!` in one of these
//! files would silently turn a model-facing message into the opaque `internal error`; this test makes that a decision.
//! The allowlist is the internal errors that must stay unmarked.

fn code_part(src: &str) -> &str {
    src.split("#[cfg(test)]").next().unwrap()
}

fn count(src: &str) -> usize {
    let c = code_part(src);
    c.matches("anyhow::bail!(").count() + c.matches("anyhow::anyhow!(").count()
}

#[test]
fn builtin_files_mark_every_model_facing_error() {
    let files: [(&str, &str, usize); 7] = [
        ("turn/read_message.rs", include_str!("../src/turn/read_message.rs"), 0),
        // the one internal error: "dispatched with the turn's media context" (a wiring bug, never for the model)
        ("turn/attachment_tools.rs", include_str!("../src/turn/attachment_tools.rs"), 1),
        ("task/tools.rs", include_str!("../src/task/tools.rs"), 0),
        // the one internal error: "schedule N vanished while firing" (the fire loop, not the tool)
        ("schedule/mod.rs", include_str!("../src/schedule/mod.rs"), 1),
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

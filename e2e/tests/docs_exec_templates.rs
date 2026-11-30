//! Docs gate for command-template tools (docs/specs/2026-11-26-v2-exec-templates.md section 4). No cluster: string presence in the
//! shipped docs, whitespace-normalised.
mod support_docs;
use support_docs::{assert_mentions, read_norm, repo_root};

const SPEC: &str = "docs/specs/2026-11-26-v2-exec-templates.md";

#[test]
fn the_tool_author_guide_documents_command_template_tools() {
    assert_mentions(
        "docs/tool-author-guide.md",
        &read_norm("docs/tool-author-guide.md"),
        &[
            "## 13. Command-template tools (no wrapper)",
            "`allow_dash`",
            "`output_max_bytes`",
            "`{slot...}`",
            "`{workspace}`",
            "may not start with \"-\"",
            "--- stderr (last lines) ---",
            "kubeclaw/exec",
            "stdin_sha256",
            "KUBECLAW_APPROVAL_MAX_ARGS_BYTES",
            "D - max(5, D/10)",
            "python3 -c {code}",
            "a successful Job",
            "`minimum`",
            "token file",
        ],
    );
}

#[test]
fn install_admin_api_and_changelog_mention_the_feature() {
    assert_mentions(
        "docs/INSTALL.md",
        &read_norm("docs/INSTALL.md"),
        &["/usr/local/bin/kubeclaw-exec", "kubeclaw-exec-install", "every node architecture", "Migration `0081`"],
    );
    assert_mentions(
        "docs/ADMIN-API.md",
        &read_norm("docs/ADMIN-API.md"),
        &["`exec`", "stdin_sha256", "\"command\""],
    );
    assert_mentions("CHANGELOG.md", &read_norm("CHANGELOG.md"), &["Command-template tools", "kubeclaw-exec"]);
}

#[test]
fn project_state_records_the_exec_risks() {
    let raw = std::fs::read_to_string(repo_root().join("docs/PROJECT-STATE.md")).expect("PROJECT-STATE.md");
    let doc = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    for n in 344..=351 {
        assert!(raw.lines().any(|l| l.starts_with(&format!("{n}. **"))), "docs/PROJECT-STATE.md has no accepted-risk entry numbered {n}");
    }
    assert_mentions(
        "docs/PROJECT-STATE.md",
        &doc,
        &["allow_dash", "SIGSTOP", "unconfined", "python3 -c {code}", "token file", "successful Job", "best effort", "`<workspace>`"],
    );
}

#[test]
fn the_spec_records_the_review_rounds_and_implementation_notes() {
    assert_mentions(
        SPEC,
        &read_norm(SPEC),
        &["## 6. Round notes", "PR_SET_DUMPABLE", "CHILD_SUBREAPER", "at most 2 s", "`workspace` is a reserved slot name"],
    );
}

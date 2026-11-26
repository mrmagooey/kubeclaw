//! Docs gate for sandbox exec (docs/specs/2026-11-26-v2-sandbox-exec.md section 4). No cluster: string presence in the shipped docs,
//! whitespace-normalised.
use std::path::PathBuf;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent().expect("e2e crate has a parent").to_path_buf()
}
fn read_norm(rel: &str) -> String {
    std::fs::read_to_string(root().join(rel))
        .unwrap_or_else(|e| panic!("reading {rel}: {e}"))
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}
fn assert_mentions(name: &str, doc: &str, needles: &[&str]) {
    let missing: Vec<&&str> = needles.iter().filter(|n| !doc.contains(**n)).collect();
    assert!(missing.is_empty(), "{name} does not mention: {missing:?}");
}

const SPEC: &str = "docs/specs/2026-11-26-v2-sandbox-exec.md";

#[test]
fn the_tool_author_guide_documents_sandboxes() {
    assert_mentions(
        "docs/tool-author-guide.md",
        &read_norm("docs/tool-author-guide.md"),
        &[
            "## 14. Sandboxes (model-written commands)",
            "kubeclaw-admin sandbox put",
            "kubeclaw/sandbox_exec",
            "`commands.mode: any`",
            "matches exactly one entry's basename",
            "use an absolute path; this sandbox has no PATH lookup",
            "effectively `any`",
            "`kubeclaw-sandbox-deny`",
            "fails closed",
            "CNI caveat",
            "`sandbox:<name>`",
            "`approval: always`",
            "`/approve CODE`",
            "`approval: never`",
            "Ephemeral `/work`",
            "LOST when the call ends",
            "may lower the sandbox's timeout, never raise it",
            "`KUBECLAW_SANDBOX_EXEC`",
            "only in a turn where an approval is reachable",
            "`invoke sandbox:<name>`",
            "`tool:*`",
            "At most 16 sandboxes",
            "the sandbox network policy is missing",
            "the sandbox changed",
            "about 90% of the timeout",
            "forces a fresh approval",
        ],
    );
}

#[test]
fn the_capability_author_guide_documents_the_sandbox_hook_source() {
    assert_mentions(
        "docs/capability-author-guide.md",
        &read_norm("docs/capability-author-guide.md"),
        &[
            "\"capability\" | \"sandbox\" | \"task\"",
            "`\"capability\"` or `\"sandbox\"` (a `kubeclaw/sandbox_exec` call)",
            "`kubeclaw/sandbox_exec` is the exception: its arguments ARE schema-checked before the guard",
        ],
    );
}

#[test]
fn install_admin_api_and_changelog_mention_the_feature() {
    assert_mentions(
        "docs/INSTALL.md",
        &read_norm("docs/INSTALL.md"),
        &[
            "| `KUBECLAW_SANDBOX_EXEC` |",
            "### Operating sandboxes (migration 0082)",
            "Migration `0082`",
            "`kubeclaw-sandbox-deny`",
            "`get` on `networkpolicies` with `resourceNames: [kubeclaw-sandbox-deny]`",
            "RuntimeClass",
            "kubeclaw_sandbox_exec_total",
            "enforces NetworkPolicy",
        ],
    );
    assert_mentions(
        "docs/ADMIN-API.md",
        &read_norm("docs/ADMIN-API.md"),
        &[
            "### PUT /admin/sandboxes/:name",
            "### GET /admin/sandboxes",
            "### DELETE /admin/sandboxes/:name",
            "\"code\": \"invalid_sandbox\"",
            "`warnings`",
            "`sandbox_approval`",
            "approval source `sandbox`",
        ],
    );
    assert_mentions("CHANGELOG.md", &read_norm("CHANGELOG.md"), &["Sandbox exec", "kubeclaw/sandbox_exec", "kubeclaw-sandbox-deny"]);
}

#[test]
fn project_state_records_the_sandbox_risks() {
    let raw = std::fs::read_to_string(root().join("docs/PROJECT-STATE.md")).expect("PROJECT-STATE.md");
    let doc = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    for n in 352..=359 {
        assert!(raw.lines().any(|l| l.starts_with(&format!("{n}. **"))), "docs/PROJECT-STATE.md has no accepted-risk entry numbered {n}");
    }
    assert_mentions(
        "docs/PROJECT-STATE.md",
        &doc,
        &["An allowlisted interpreter is arbitrary code", "CNI enforcing NetworkPolicy", "prompts on every call", "`/work` is ephemeral", "per-principal", "first_use_per_conversation", "30 s when present and 5 s when missing", "No attachments in sandboxes"],
    );
}

#[test]
fn the_spec_records_the_implementation_notes() {
    assert_mentions(
        SPEC,
        &read_norm(SPEC),
        &["## 6. Implementation notes", "invalid_sandbox", "`INTERPRETERS`", "`check_sandbox_row`", "`ReadyCache` TTLs", "Profile unbound is refused at spawn", "No token for `none`"],
    );
}

#[test]
fn the_fixture_image_and_overlay_are_wired() {
    assert_mentions(
        "e2e/build-images.sh",
        &read_norm("e2e/build-images.sh"),
        &["\"tool-sandbox-fixture:e2e=tool-sandbox-fixture\""],
    );
    assert_mentions("e2e/images.Dockerfile", &read_norm("e2e/images.Dockerfile"), &["AS tool-sandbox-fixture", "USER 65532:65532"]);
    assert_mentions("e2e/manifests/kustomization.yaml", &read_norm("e2e/manifests/kustomization.yaml"), &["KUBECLAW_SANDBOX_EXEC"]);
}

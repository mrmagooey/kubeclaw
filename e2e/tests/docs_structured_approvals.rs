//! Docs gate for structured tool-call approvals. No cluster: string presence in the shipped docs, whitespace-normalised.
use std::path::PathBuf;

fn read_norm(rel: &str) -> String {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("e2e crate has a parent")
        .to_path_buf();
    std::fs::read_to_string(root.join(rel))
        .unwrap_or_else(|e| panic!("reading {rel}: {e}"))
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}
fn assert_mentions(name: &str, doc: &str, needles: &[&str]) {
    let missing: Vec<&&str> = needles.iter().filter(|n| !doc.contains(**n)).collect();
    assert!(missing.is_empty(), "{name} does not mention: {missing:?}");
}

#[test]
fn adapter_guide_documents_structured_approvals() {
    assert_mentions(
        "channel-adapter-guide.md",
        &read_norm("docs/channel-adapter-guide.md"),
        &[
            "text for an adapter that did not declare `approvals`, controls for one that did",
            "**Structured approvals (`Features.approvals`, field 12).**",
            "`CoordinatorMsg.approval_request` (field 7)",
            "`ApprovalRequest { approval, arguments_json, prompt_text }`",
            "`ApprovalResolved { approval_id, state, resolution, conversation_ref }`",
            "`control = CONTROL_APPROVE` (2) or `CONTROL_DENY` (3)",
            "`approval_id` (field 14)",
            "`arguments_sha256` (field 15",
            "the key is burned even when nothing matches",
            "`no_pending_approval`",
            "`none`, `adapter_attested` and `oidc_jwt`",
            "On `matrix_event` and `signed_webhook` it is false",
            "`approval_control_not_supported`",
            "approval controls are not available on this channel; reply with /approve or /deny",
            "a group that sees the text prompt sees the frame",
            "never stored and never resent",
            "only if THAT session declared `approvals`",
            "no `ApprovalResolved` is sent",
            "`approval_control_wellformed`",
        ],
    );
}

#[test]
fn admin_api_documents_both_approval_groups() {
    assert_mentions(
        "ADMIN-API.md",
        &read_norm("docs/ADMIN-API.md"),
        &[
            "## User approvals",
            "## Approvals",
            "### GET /v1/approvals",
            "### GET /v1/approvals/:id",
            "### POST /v1/approvals/:id/decision",
            "### GET /v1/approvals/events",
            "### GET /admin/approvals",
            "### GET /admin/approvals/:id",
            "### POST /admin/approvals/:id/deny",
            "`403 approvals_key_required`",
            "`403 approvals_key_self_only`",
            "`409 not_pending`",
            "`409 arguments_mismatch`",
            "`429 too_many_streams`",
            "within 5 seconds",
            "30 second whole-request timeout",
            "`: keepalive` comment every 15 seconds",
            "64 streams per coordinator process and 4 per principal",
            "`EventSource` cannot send an `Authorization` header",
            "Anonymous approvals are invisible here",
            "`\"approvals\": true`",
            "`admin:approvals`",
            "There is deliberately no admin approve",
            "An operator declined this tool call.",
            "`operator_denied`",
        ],
    );
}

#[test]
fn install_chain_documents_grant_label_changelog_and_state() {
    assert_mentions(
        "INSTALL.md",
        &read_norm("docs/INSTALL.md"),
        &[
            "| `admin:approvals` |",
            "so its pod needs the `kubeclaw.io/admin-client: \"true\"` label too",
        ],
    );
    assert_mentions(
        "CHANGELOG.md",
        &read_norm("CHANGELOG.md"),
        &["Structured tool-call approvals", "`Features.approvals` (field 12)", "migration `0070`"],
    );
    assert_mentions(
        "PROJECT-STATE.md",
        &read_norm("docs/PROJECT-STATE.md"),
        &[
            "### From structured approvals, `docs/specs/2026-11-20-v2-structured-approvals.md`",
            "BUILT on feat/structured-approvals, not merged",
            "No cross-replica wake",
            "A coordinator restart cancels every pending approval",
            "invisible to the user API",
            "Operator identity",
            "No `ApprovalResolved` frame after a cancel",
            "burned on a mismatch",
            "Follow-ups: kc-web approve and deny buttons",
        ],
    );
}

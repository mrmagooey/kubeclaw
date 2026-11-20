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
            "`approval_id` (field 14, the request's `approval.id`)",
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
            "`rewritten_by`, `arguments_sha256`",
            "`record_failed` or `coordinator_restart`",
            "ignore an `approval_id` you do not know",
            "sends the control, never the code",
            "`duplicate_delivery`",
            "`identity_unavailable`",
            "`turn_timed_out` on a deadline",
        ],
    );
}

#[test]
fn admin_api_documents_both_approval_groups() {
    assert_mentions(
        "ADMIN-API.md",
        &read_norm("docs/ADMIN-API.md"),
        &[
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
            "\"approvals\": false}`",
            "`/v1/approvals*` routes (see [User approvals](#user-approvals))",
            "`400 invalid_decision`",
            "`invalid_state`",
            "with `via` `api`",
            "\"arguments\": {\"path\": \"/data/old.csv\"}",
            "`KUBECLAW_APPROVAL_TIMEOUT_SECONDS`, default 120 s",
            "event: snapshot",
            "event: approval.resolved",
            "`source.kind` is `registry`",
            "`guard_ask`",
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

/// Headings are pinned at the start of a line in the raw file (the normalised text has no line starts).
#[test]
fn admin_api_has_both_approval_groups_as_headings() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent().expect("e2e crate has a parent").to_path_buf();
    let raw = std::fs::read_to_string(root.join("docs/ADMIN-API.md")).expect("reading ADMIN-API.md");
    let raw = format!("\n{raw}");
    for h in [
        "\n## User approvals\n",
        "\n## Approvals\n",
        "\n### GET /v1/approvals\n",
        "\n### GET /v1/approvals/:id\n",
        "\n### POST /v1/approvals/:id/decision\n",
        "\n### GET /v1/approvals/events\n",
        "\n### GET /admin/approvals\n",
        "\n### GET /admin/approvals/:id\n",
        "\n### POST /admin/approvals/:id/deny\n",
    ] {
        assert!(raw.contains(h), "ADMIN-API.md lacks the heading line {h:?}");
    }
}

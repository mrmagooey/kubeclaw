//! Docs gate for attachment handles (docs/specs/2026-10-28-v2-attachment-handles.md section 5). No cluster: string presence in the
//! shipped docs, whitespace-normalised, plus the stale phrases that must be gone.
use std::path::PathBuf;

fn read_norm(rel: &str) -> String {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent().expect("e2e crate has a parent").to_path_buf();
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
fn assert_gone(name: &str, doc: &str, stale: &[&str]) {
    for s in stale {
        assert!(!doc.contains(s), "{name} still says: {s}");
    }
}

#[test]
fn the_capability_author_guide_documents_handles_the_route_and_the_manifest_flag() {
    let doc = read_norm("docs/capability-author-guide.md");
    assert_mentions("capability-author-guide.md", &doc, &[
        "`uses.attachments`",
        "`GET /v1/attachments/:handle`",
        "can `GET /v1/attachments/:handle` on the workload gateway with the `x-kubeclaw-delegation` header",
        "`att_` followed by the first 12 hex characters of the file's sha256",
        "[attachment att_...: <name>, <mime>, <n> bytes]",
        "`kubeclaw/read_attachment`",
        "`kubeclaw/list_attachments`",
        "`attachment_not_found`", "`ambiguous_handle`", "`no_conversation`", "`not_declared`", "`quota_exceeded`",
        "`X-Kubeclaw-Attachment-Name`",
        "the 1 MiB result cap does not apply to attachment downloads",
        "`attachment_fetch`",
        "[tool file: <mime>, <n> bytes]",
        "a service-mode token cannot fetch attachments",
        "every conversation participant's capability can fetch any attachment posted to that conversation",
    ]);
    assert_gone("capability-author-guide.md", &doc, &[
        "Capability tools cannot fetch the user's attachments",
        "there is no attachment handle or fetch route for it to use",
    ]);
}

#[test]
fn the_tool_author_guide_documents_the_gateway_fetch_and_keeps_the_workspace_current_message_only() {
    let doc = read_norm("docs/tool-author-guide.md");
    assert_mentions("tool-author-guide.md", &doc, &[
        "`uses.attachments`",
        "`KUBECLAW_GATEWAY_URL`",
        "`KUBECLAW_DELEGATION_TOKEN`",
        "The workspace holds only the current message's attachments; fetch an earlier one through the gateway by handle.",
        "`GET $KUBECLAW_GATEWAY_URL/v1/attachments/<handle>`",
        "with the header `x-kubeclaw-delegation: $KUBECLAW_DELEGATION_TOKEN`",
    ]);
}

#[test]
fn the_server_guide_says_gateway_fetches_are_not_hooked_and_read_attachment_reaches_hooks_as_a_label() {
    assert_mentions("capability-server-guide.md", &read_norm("docs/capability-server-guide.md"), &[
        "Gateway attachment downloads are not hooked",
        "`kubeclaw/read_attachment` results reach `on_tool_result` as a label, never the bytes; a `retained_text` result reaches it as the retained text",
    ]);
}

#[test]
fn the_channel_guide_describes_the_label_not_the_old_placeholder() {
    let doc = read_norm("docs/channel-adapter-guide.md");
    assert_mentions("channel-adapter-guide.md", &doc, &[
        "`[attachment att_<12 hex>: <name>, <mime>, <size> bytes]`",
        "later turns see just the `[attachment att_...: ...]` label",
        "an `audio/` type whose subtype is malformed",
        "1 to 127 characters of lowercase letters, digits and `!#$&^_.+-`",
    ]);
    assert_gone("channel-adapter-guide.md", &doc, &[
        "later turns see just the `[attachment: ...]` placeholder",
        "shows the model `[attachment: <name>, <mime>, <size> bytes]`",
    ]);
}

#[test]
fn install_documents_the_grants_the_flag_the_quota_the_audit_and_the_group_exposure() {
    let install = read_norm("docs/INSTALL.md");
    let section = install.split("## Operating attachment handles").nth(1).expect("INSTALL.md needs an 'Operating attachment handles' section");
    let section = section.split(" ## ").next().unwrap();
    assert_mentions("INSTALL.md attachment handles", section, &[
        "migration `0057_quota_kind_attachment_fetch.sql`",
        "`tool:kubeclaw/read_attachment`", "`tool:kubeclaw/list_attachments`",
        "`uses.attachments`",
        "`kubeclaw-admin quota set --user <name> --kind attachment_fetch`",
        "no bucket is seeded",
        "the anonymous principal is refused",
        "conversation-wide",
        "`attachment:<channel_instance>:<conversation_ref>:<handle>`",
        "`message_id=`",
        "Gateway downloads are not seen by `on_tool_result`",
        "5 MiB",
        "roll all coordinators before registering a manifest with `uses.attachments`",
        "an existing `attachment_fetch` row is inert",
        "is not a valid quota kind",
        "files the assistant delivered in the conversation are also reachable by handle",
    ]);
}

#[test]
fn the_changelog_the_specs_and_project_state_record_the_feature() {
    let log = read_norm("CHANGELOG.md");
    let v010 = &log[log.find("## [0.1.0]").expect("0.1.0 section")..];
    assert_mentions("CHANGELOG.md [0.1.0]", v010, &[
        "Attachment handles", "`kubeclaw/read_attachment`", "`GET /v1/attachments/:handle`", "`uses.attachments`", "migration `0057`",
        "`[tool file: <mime>, <n> bytes]`",
        "a malformed audio type is now refused with the same `415`",
    ]);
    assert_mentions("tool-attachments spec", &read_norm("docs/specs/2026-09-30-v2-tool-attachments.md"), &[
        "Amendment (attachment handles, 2026-10-28)", "A3", "A12", "A13", "the workspace frame is unchanged",
    ]);
    assert_mentions("triage spec", &read_norm("docs/specs/2026-10-19-v2-issue-triage-119-171.md"), &[
        "Resolved by docs/specs/2026-10-28-v2-attachment-handles.md",
    ]);
    assert_mentions("PROJECT-STATE.md", &read_norm("docs/PROJECT-STATE.md"), &[
        "From attachment handles, `docs/specs/2026-10-28-v2-attachment-handles.md`",
        "per-iteration re-send", "12 hex", "service-mode",
        "returns 500 without a deny audit row",
    ]);
}

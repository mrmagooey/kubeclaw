//! Docs gate for data governance (risks 421-428, the INSTALL texts and variables, the adapter guide, scenario-gaps row, changelog, the
//! e2e overlay). No cluster: string presence in the shipped docs, whitespace-normalised.
mod support_docs;
use support_docs::{assert_absent, assert_mentions, read_norm};

#[test]
fn project_state_has_risks_421_to_428_and_a_reworded_risk_33() {
    let doc = read_norm("docs/PROJECT-STATE.md");
    let plain = doc.replace("**", "");
    for (n, title) in [
        (
            421,
            "Conversation retention never ages an always-active conversation.",
        ),
        (422, "The hold is a manual per-conversation flag."),
        (423, "Audit export can miss a late-committing row."),
        (
            424,
            "Self-erasure on `none` and `adapter_attested` channels trusts the adapter-asserted identity.",
        ),
        (
            425,
            "An interrupted self-erase leaves the account disabled and partly erased.",
        ),
        (
            426,
            "Restoring an older dump resurrects erased users, deleted conversations and retention-removed data.",
        ),
        (
            427,
            "The post-restore sweep hold needs an operator release.",
        ),
        (
            428,
            "A restore that does not use `restore.sh` writes no marker and holds nothing; the retention preview is an upper bound.",
        ),
    ] {
        assert!(
            plain.contains(&format!("{n}. {title}")),
            "docs/PROJECT-STATE.md lacks risk {n}: {title}"
        );
    }
    assert_mentions(
        "docs/PROJECT-STATE.md",
        &doc,
        &[
            "Message storage grows without bound. **Partially mitigated, still open.**",
            "an always-active conversation is never aged (no message-level pruning; an operator can delete it)",
        ],
    );
}

#[test]
fn install_describes_retention_self_erasure_audit_export_and_the_restore_hold() {
    let doc = read_norm("docs/INSTALL.md");
    assert_mentions(
        "docs/INSTALL.md",
        &doc,
        &[
            // Conversation retention.
            "`KUBECLAW_RETENTION_CONVERSATION_DAYS`",
            "`kubeclaw-admin conversation hold <id>`",
            "`kubeclaw-admin retention conversations",
            "**Rolling it out.** Run the preview first",
            "A **shared or group conversation is erased for every member** when it is idle",
            "is **never aged**",
            // Self-erasure.
            "`KUBECLAW_SELF_ERASE`",
            "**Self-erasure (`/forget-me`).**",
            "Reply ERASE ME within 2 minutes to confirm.",
            "Your account is being erased. Messages you send from now on are refused.",
            "That confirmation expired. Send /forget-me again to start over.",
            "Accounts with administrator access cannot be erased this way. Ask another operator.",
            "a **compromised or malicious adapter can erase any non-admin human account it can impersonate**",
            "`kubeclaw_self_erase_total{outcome=\"failed\"}`",
            "`kubeclaw-admin user erase <username>`",
            // Audit export.
            "### Audit export",
            "`kubeclaw-admin audit export`",
            "`--after-id`",
            "**The export leaves the newest rows for the next pull**",
            "`429` `export_limit`",
            // Backup and restore hold.
            "### Upgrading to data governance (migration 0094)",
            "`kubeclaw-admin volume orphans list`",
            "`kubeclaw-admin volume orphans release --expected-orphans <n>`",
            "`kubeclaw_volume_orphan_sweep_held`",
            "The hold is never released automatically",
            "Restoring an older dump resurrects erased users, deleted conversations and retention-removed data.",
            "**Re-run the erasures performed since the dump.**",
        ],
    );
    assert_absent(
        "docs/INSTALL.md",
        &doc,
        &[
            "Warning: restoring a dump older than a managed volume deletes that volume and its data.",
            "Managed volumes after a restore (decide this before step 7)",
        ],
    );
}

#[test]
fn the_admin_api_and_the_adapter_guide_describe_the_new_routes_and_commands() {
    assert_mentions(
        "docs/ADMIN-API.md",
        &read_norm("docs/ADMIN-API.md"),
        &[
            "### GET /admin/audit/authz/export",
            "### PUT /admin/conversations/:id/hold",
            "### GET /admin/retention/conversations/preview",
            "### GET /admin/volumes/orphans",
            "### POST /admin/volumes/orphans/release",
            "`export_limit`",
            "`orphans_changed`",
            "`no_hold`",
            "`retention`",
            "`self`",
        ],
    );
    assert_mentions(
        "docs/channel-adapter-guide.md",
        &read_norm("docs/channel-adapter-guide.md"),
        &[
            "**`/forget-me` and `ERASE ME` (self-erasure).**",
            "`self_erase_refused`",
            "| `conversation_retention_days` |",
        ],
    );
}

#[test]
fn scenario_gaps_marks_data_governance_present_with_its_limits() {
    let doc = read_norm("docs/scenario-gaps.md");
    assert_mentions(
        "docs/scenario-gaps.md",
        &doc,
        &[
            "| Data governance | present |",
            "`/forget-me`",
            "`kubeclaw-admin audit export`",
            "post-restore sweep hold",
            "an always-active conversation is never aged",
            "restoring an older dump resurrects erased users and deleted conversations",
        ],
    );
    assert_absent(
        "docs/scenario-gaps.md",
        &doc,
        &[
            "Absent: a retention policy for conversations (risk 33), an audit export, user self-erasure",
            "No user-initiated \"forget me\" that fans out",
        ],
    );
}

#[test]
fn changelog_has_the_data_governance_entry() {
    assert_mentions(
        "CHANGELOG.md",
        &read_norm("CHANGELOG.md"),
        &[
            "Data governance",
            "`0094`",
            "every restore needs an operator action",
            "`kubeclaw-admin volume orphans release --expected-orphans <n>`",
            "`KUBECLAW_RETENTION_CONVERSATION_DAYS`",
            "`KUBECLAW_SELF_ERASE`",
            "`/forget-me`",
            "`kubeclaw-admin audit export`",
        ],
    );
}

#[test]
fn the_e2e_overlay_enables_self_erase_and_the_restore_script_documents_the_marker() {
    assert_mentions(
        "e2e/manifests/kustomization.yaml",
        &read_norm("e2e/manifests/kustomization.yaml"),
        &["name: KUBECLAW_SELF_ERASE", "value: \"true\""],
    );
    assert_mentions(
        "deploy/components/postgres-backup/restore.sh",
        &read_norm("deploy/components/postgres-backup/restore.sh"),
        &[
            "-- BEGIN kubeclaw_restore",
            "-- END kubeclaw_restore",
            "INSERT INTO kubeclaw_restore",
        ],
    );
}

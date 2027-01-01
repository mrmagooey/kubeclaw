//! Docs gate for task-bound direct tool calls (docs/specs/2027-01-01-v2-task-bound-tool-calls.md). No cluster: string presence in the
//! shipped docs, whitespace-normalised.
mod support_docs;
use support_docs::{assert_changelog_mentions, assert_mentions, highest_risk, read_norm, read_raw};

#[test]
fn install_documents_the_grant_the_scope_the_split_quotas_the_erase_and_the_host_target_answer() {
    let doc = read_norm("docs/INSTALL.md");
    assert_mentions(
        "INSTALL.md (Direct tool calls)",
        &doc,
        &[
            "**Binding a call to a task.**",
            "`invoke task_call:<capability>` for the integration user AND in the `kubeclaw-api` ceiling role",
            "`kubeclaw-admin user set-integration <user> on`",
            "`403 task_not_permitted`",
            "`404 not_found` naming `bound_task`",
            "the task's `kc-task-<root>` NetworkPolicy",
            "`target_scope_too_late`",
            "the approval gate (the integration user decides, never the task's user)",
            "Erasing the task's user erases the calls bound to its tasks",
            "A profile pod reaches a task's HOST targets only through the broker with the scoped token; there is no CONNECT path and no layer-3 rule for names.",
            "`0135_tool_call_binding.sql`",
            "[--bound-task-capability <capability> --bound-task <external_id>]",
            "but for the caller's `tool_invocation` quota and running-task cap",
        ],
    );
}

#[test]
fn admin_api_documents_the_body_member_the_keys_and_the_refusal_order() {
    let doc = read_norm("docs/ADMIN-API.md");
    assert_mentions(
        "ADMIN-API.md (Tool calls API)",
        &doc,
        &[
            "- **Task-bound calls.**",
            "`bound_task` (optional object `{capability, external_id}`",
            "`403 api_not_permitted`; `403 task_not_permitted` (the grant); `409 idempotency_key_used` (and the replay `200`); `404 not_found` (`field` `bound_task`);",
            "`subject` is `{id}` of that task's user, else `null`: the id only, never a username.",
            "`bound_task` (`{id, capability, external_id}` of the task a task-bound call was bound to, else `null`) and `subject`",
            "| `task_not_permitted` | 403 |",
            "| `invalid_bound_task` | 400 |",
        ],
    );
}

#[test]
fn the_specs_the_guide_and_the_changelog_record_it() {
    let spec = read_norm("docs/specs/2027-01-01-v2-task-bound-tool-calls.md");
    assert_mentions(
        "the spec",
        &spec,
        &[
            "### D2. Who may bind a call to which task",
            "## 3. Threats",
            "## 4. As built",
            "Risks 633 to 637.",
        ],
    );
    let scope = read_norm("docs/specs/2026-12-24-v2-task-target-scope.md");
    assert_mentions(
        "the target scope spec",
        &scope,
        &["Amended by `docs/specs/2027-01-01-v2-task-bound-tool-calls.md`"],
    );
    let calls = read_norm("docs/specs/2026-12-05-v2-tool-call-api.md");
    assert_mentions(
        "the tool call spec",
        &calls,
        &["**Amended (task-bound calls):**"],
    );
    let guide = read_norm("docs/capability-author-guide.md");
    assert_mentions(
        "capability-author-guide.md",
        &guide,
        &[
            "### Integrations that call tools for their users",
            "| `POST /v1/tool-calls` | yes | yes | yes | lever | lever |",
            "- **Target scope, row 8, `lever`.**",
        ],
    );
    assert_changelog_mentions(&[
        "`bound_task: {capability, external_id}`",
        "`invoke task_call:<capability>`",
    ]);
}

#[test]
fn project_state_carries_the_task_bound_call_risks() {
    let doc = read_norm("docs/PROJECT-STATE.md");
    assert_mentions(
        "PROJECT-STATE.md (risks 633 to 637)",
        &doc,
        &[
            "633. **A task-call grant reaches every running task of its capability, for every user, and spends those users' start quotas (task-bound direct tool calls).**",
            "634. **The caller decides the approvals of a bound call, never the task's user (task-bound direct tool calls).**",
            "635. **Revoking the grant or the integration flag does not stop running bound calls (task-bound direct tool calls).**",
            "636. **The per-subject API cap can be exceeded by concurrent starts through different callers (task-bound direct tool calls).**",
            "637. **The `tool_invocation` quota and the running-task cap of a bound call stay the caller's (task-bound direct tool calls).**",
            "- **Task-bound direct tool calls (`docs/specs/2027-01-01-v2-task-bound-tool-calls.md`):**",
        ],
    );
    assert!(highest_risk(&read_raw("docs/PROJECT-STATE.md")) >= 637);
}

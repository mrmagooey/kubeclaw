//! Docs gate for the external agent-run API (spec `docs/specs/2026-12-02-v2-agent-run-api.md` sections 13 to 15): the INSTALL section and
//! its commands, the two operator steps, the ADMIN-API group, the capability guide 5q note, the scenario row, risks 434-440, the
//! changelog entry and the e2e overlay. No cluster: string presence in the shipped docs, whitespace-normalised.
mod support_docs;
use support_docs::{assert_absent, assert_heading, assert_mentions, read_norm, read_raw};

#[test]
fn install_has_the_agent_runs_api_section_with_the_two_operator_steps() {
    let raw = read_raw("docs/INSTALL.md");
    assert_heading("docs/INSTALL.md", &raw, "## Operating subagents");
    assert_heading("docs/INSTALL.md", &raw, "### The agent runs API");
    let at = raw.find("## Operating subagents").unwrap();
    let section = raw.find("### The agent runs API").unwrap();
    let next = raw
        .find("## Operating externally-deployed capabilities")
        .unwrap();
    assert!(
        at < section && section < next,
        "the section must sit under Operating subagents"
    );

    let doc = read_norm("docs/INSTALL.md");
    assert_mentions(
        "docs/INSTALL.md",
        &doc,
        &[
            // Enabling.
            "**Enable it.** Set `KUBECLAW_AGENT_RUN_API=true` on the coordinator",
            "the routes answer `404 agent_run_api_disabled`",
            "the system channel instance `kubeclaw-api`",
            "no adapter can attach to `kubeclaw-api`",
            // The two operator steps and their commands.
            "**Set it up: two operator steps, both required.**",
            "every start is `403 api_not_permitted` (fail closed)",
            "# Step 1: a role bound to the CHANNEL INSTANCE",
            "kubeclaw-admin role put api-runner --file api-runner.json",
            "kubeclaw-admin binding create --role api-runner --subject-kind channel_instance --subject kubeclaw-api",
            "# Step 2: the instance's ceiling_role, the same role.",
            "PUT replaces the WHOLE instance: read it, keep its fields, and send \"type\": \"api\" again.",
            "kubeclaw-admin channel-instance get kubeclaw-api",
            "{\"id\": \"kubeclaw-api\", \"type\": \"api\", \"config\": {}, \"ceiling_role\": \"api-runner\"}",
            "kubeclaw-admin channel-instance put --file kubeclaw-api.json",
            "A role bound without the `ceiling_role`, or the reverse, leaves the API closed.",
            // The user side.
            "**Grant the users.**",
            "`invoke api:agent_runs`, `invoke agent:<profile>`",
            "kubeclaw-admin api-key create --username <name> --name <label>",
            // Caps, budgets, quotas, idempotency, approvals, retention, limits.
            "**Caps.** `KUBECLAW_AGENT_RUN_API_MAX_PER_PRINCIPAL` (default 5, `1..=20`)",
            "`429 too_many_runs`",
            "20 running background tasks per user over every task source",
            "`KUBECLAW_AGENT_MAX_BACKGROUND`",
            "**Budgets and quotas on `kubeclaw-api`.**",
            "kubeclaw-admin quota set --channel-instance kubeclaw-api --kind agent_run",
            "kubeclaw-admin usage budget set --channel-instance kubeclaw-api",
            "**Idempotency.**",
            "`409 idempotency_key_used`",
            "**Approvals.**",
            "decides it on `/v1/approvals`",
            "**Retention and growth.**",
            "Set `conversation_retention_days` on `kubeclaw-api`",
            "`KUBECLAW_RETENTION_AGENT_RUN_DAYS` and `KUBECLAW_RETENTION_TASK_RESULT_DAYS`",
            "at most 16000 characters",
            "**Limits.** One coordinator replica",
            "Accepted risks 434 to 440",
            // The upgrade note.
            "**Upgrading to the agent runs API (migration 0096).**",
            "check constraint on `agent_run.started_by`",
            // The commands (each `run` path).
            "`kubeclaw-admin run start --profile <p> (--task <text> | --task-file <path|->) [--deadline-seconds <n>] [--approvals] [--idempotency-key <k>] [--wait <0-25>]`",
            "`kubeclaw-admin run list [--status <s>] [--profile <p>] [--cursor <c>]`",
            "`kubeclaw-admin run get <id> [--wait <0-25>]`",
            "`kubeclaw-admin run wait <id> [--timeout <seconds>]`",
            "`kubeclaw-admin run cancel <id>`",
            "`kubeclaw-admin run delete <id>`",
            // The two variables.
            "| `KUBECLAW_AGENT_RUN_API` | `false` |",
            "| `KUBECLAW_AGENT_RUN_API_MAX_PER_PRINCIPAL` | `5` |",
        ],
    );
}

#[test]
fn install_charges_agent_run_to_the_principal_and_the_channel() {
    let doc = read_norm("docs/INSTALL.md");
    assert_mentions(
        "docs/INSTALL.md",
        &doc,
        &["`agent_run` is charged once per run and consumes both the principal's bucket and the bucket of the run's channel instance"],
    );
    assert_absent(
        "docs/INSTALL.md",
        &doc,
        &["`agent_run` is charged once per run to the principal only (never the channel)"],
    );
}

#[test]
fn the_admin_api_has_the_agent_runs_group_and_the_guide_tells_the_two_routes_apart() {
    let raw = read_raw("docs/ADMIN-API.md");
    for heading in [
        "## Agent runs API",
        "### POST /v1/agent-runs",
        "#### The workload gateway route",
        "### GET /v1/agent-runs",
        "### GET /v1/agent-runs/:id",
        "### POST /v1/agent-runs/:id/cancel",
        "### DELETE /v1/agent-runs/:id",
    ] {
        assert_heading("docs/ADMIN-API.md", &raw, heading);
    }
    assert_mentions(
        "docs/ADMIN-API.md",
        &read_norm("docs/ADMIN-API.md"),
        &[
            "`api_not_permitted`",
            "`agent_run_api_disabled`",
            "`idempotency_key_used`",
            "`request_in_progress`",
            "`run_not_terminal`",
            "`reserved_channel`",
        ],
    );
    assert_mentions(
        "docs/capability-author-guide.md",
        &read_norm("docs/capability-author-guide.md"),
        &[
            "**Two routes share the path `POST /v1/agent-runs`.**",
            "it is synchronous (the call returns the report when the run ends), a capability calls it with a capability delegation token in `x-kubeclaw-delegation`",
            "it is asynchronous (`202` with a run id, then `GET /v1/agent-runs/<id>`), it is called with a user session token or an API key, and it is not available to a capability",
        ],
    );
}

#[test]
fn scenario_gaps_marks_the_external_run_agent_api_present_with_its_limits() {
    let doc = read_norm("docs/scenario-gaps.md");
    assert_mentions(
        "docs/scenario-gaps.md",
        &doc,
        &[
            "| External run-agent API | present |",
            "`kubeclaw-admin run start|list|get|wait|cancel|delete`",
            "`ceiling_role`",
            "`KUBECLAW_AGENT_RUN_API=true`",
            "no attachments on a start, no transcript, no event stream",
            "accepted risks 434-440",
        ],
    );
    assert_absent(
        "docs/scenario-gaps.md",
        &doc,
        &[
            "| External run-agent API | partial |",
            "Absent: a public API for an external (non-capability) client to start and follow a run.",
        ],
    );
}

#[test]
fn project_state_has_the_row_the_numbers_and_risks_434_to_440() {
    let doc = read_norm("docs/PROJECT-STATE.md");
    let plain = doc.replace("**", "");
    for (n, title) in [
        (434, "Idempotency compares only the key and profile."),
        (
            435,
            "The API cap and the headroom check read counts before the insert.",
        ),
        (436, "Approvals need a session or an `approvals: true` key."),
        (437, "The two-step ceiling setup is easy to half-do."),
        (438, "Growth."),
        (439, "Results are text."),
        (440, "One replica."),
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
            "| **External agent-run API** |",
            "highest migration `0096`",
            "highest accepted risk 440 (next is 441)",
            "`KUBECLAW_AGENT_RUN_API_MAX_PER_PRINCIPAL` (default 5)",
            "The scenario \"External run-agent API\" is `present`.",
            "### From the external agent-run API, `docs/specs/2026-12-02-v2-agent-run-api.md` section 15",
        ],
    );
}

#[test]
fn changelog_and_doc_tests_name_the_agent_run_api() {
    assert_mentions(
        "CHANGELOG.md",
        &read_norm("CHANGELOG.md"),
        &[
            "External agent-run API",
            "migration `0096`",
            "`kubeclaw-admin run start|list|get|wait|cancel|delete`",
            "**Operator action to use it: two steps, closed until both are done.**",
            "`kubeclaw-admin binding create --subject-kind channel_instance --subject kubeclaw-api`",
            "`KUBECLAW_AGENT_RUN_API=true`",
            "`KUBECLAW_AGENT_RUN_API_MAX_PER_PRINCIPAL`",
            "`kubeclaw_agent_api_runs_total{outcome}`",
            "risks 434-440",
        ],
    );
    assert_mentions(
        "docs/DOC-TESTS.md",
        &read_norm("docs/DOC-TESTS.md"),
        &["`docs_agent_run_api.rs` pins the agent runs API docs"],
    );
}

#[test]
fn the_e2e_overlay_enables_the_api() {
    assert_mentions(
        "e2e/manifests/kustomization.yaml",
        &read_norm("e2e/manifests/kustomization.yaml"),
        &["name: KUBECLAW_AGENT_RUN_API", "value: \"true\""],
    );
}

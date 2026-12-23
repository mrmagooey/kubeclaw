//! Docs gate for warm sandboxes (docs/specs/2026-11-26-v2-warm-sandboxes.md section 4). No cluster: string presence in the shipped docs and
//! files, whitespace-normalised.
mod support_docs;
use support_docs::{assert_mentions, read_norm, repo_root};

#[test]
fn the_tool_author_guide_documents_warm_sandboxes_and_first_use() {
    assert_mentions(
        "docs/tool-author-guide.md",
        &read_norm("docs/tool-author-guide.md"),
        &[
            "### Warm sandboxes (`warm`) and `approval: first_use`",
            "docs/specs/2026-11-26-v2-warm-sandboxes.md",
            "`KUBECLAW_SANDBOX_WARM=true`",
            "`deploy/components/warm-sandboxes`",
            "Files in /work persist between calls in this conversation (up to 15 min idle, 1 h total); processes do not.",
            "**processes do not**",
            "`idle_seconds` (default 900, `60` to `max_seconds`)",
            "`max_seconds` (default 3600, `300` to the operator ceiling `KUBECLAW_SANDBOX_WARM_MAX_SECONDS`",
            "`activeDeadlineSeconds`",
            "`KUBECLAW_SANDBOX_WARM_PER_PRINCIPAL`",
            "`KUBECLAW_SANDBOX_WARM_TOTAL`",
            "`too many warm sandboxes are running; try again later`",
            "`the sandbox is busy; try again`",
            "(a new sandbox was started; earlier files in /work are gone)",
            "`warm` with `credentials` is refused",
            "`the sandbox connection failed`",
            "`warm sandboxes are not enabled on this install`",
            "**`approval: first_use`**",
            "an **allowlist** (never `commands.mode: any`)",
            "**no interpreter**",
            "**once per command per pod**",
            "`the sandbox was replaced; try again`",
            "`sandbox.first_use_preapproved`",
            "approved on every call",
            "warm sandboxes add risks 362 to 368",
        ],
    );
}

#[test]
fn install_documents_the_component_the_accepted_risk_and_the_switches() {
    assert_mentions(
        "docs/INSTALL.md",
        &read_norm("docs/INSTALL.md"),
        &[
            "| `KUBECLAW_SANDBOX_WARM` |",
            "| `KUBECLAW_SANDBOX_WARM_MAX_SECONDS` |",
            "| `KUBECLAW_SANDBOX_WARM_PER_PRINCIPAL` |",
            "| `KUBECLAW_SANDBOX_WARM_TOTAL` |",
            "| `KUBECLAW_SANDBOX_WARM_TASK_MAX_SECONDS` |",
            "| `KUBECLAW_SANDBOX_WARM_TASK_PER_PRINCIPAL` |",
            "a user running three engine tasks needs `KUBECLAW_SANDBOX_WARM_TASK_PER_PRINCIPAL` of at least 3",
            "### Warm sandboxes (migration 0083)",
            "`deploy/components/warm-sandboxes`",
            "`kubeclaw-coordinator-warm-sandboxes`",
            "`pods/exec` `create` and `get`",
            "can exec into ANY pod of its namespace",
            "`SelfSubjectAccessReview`",
            "cached until the coordinator restarts",
            "`deploy/components/single-namespace`",
            "`deploy/reference/deployer/deployer-rbac.yaml`",
            "`kubeclaw_sandbox_warm_starts_total{sandbox}`",
            "`kubeclaw_sandbox_warm_stops_total{sandbox,reason}`",
            "`kubeclaw_sandbox_warm_active`",
            "`task_ended`, `volume_erased`",
            "stops the task's pods within one sweep (30 s)",
            "`kubeclaw-exec serve`",
            "See PROJECT-STATE risks 362-368.",
            "**Task-scoped pods.**",
            "the six environment variables (`KUBECLAW_SANDBOX_WARM`, `KUBECLAW_SANDBOX_WARM_MAX_SECONDS`",
            "### Upgrading to task-scoped workspaces (migration 0123)",
            "`kubeclaw_sandbox_warm_waits_total{scope}`",
            "`kubeclaw_sandbox_warm_wait_seconds_total{scope}`",
        ],
    );
}

#[test]
fn the_task_scope_is_documented_in_the_guide_the_specs_and_the_changelog() {
    assert_mentions(
        "docs/tool-author-guide.md",
        &read_norm("docs/tool-author-guide.md"),
        &[
            "`warm.scope`",
            "`KUBECLAW_SANDBOX_WARM_TASK_MAX_SECONDS`",
            "Files in /work persist between calls in this task (up to 15 min idle, 1 h total); processes do not.",
            "Processes do not persist between calls; files in /work persist for this task.",
            "(a new sandbox was started; earlier processes are gone; files in /work are kept)",
            "`available only in background runs`",
            "`this sandbox needs a conversation`",
            "`the task has ended`",
        ],
    );
    assert_mentions(
        "docs/specs/2026-11-26-v2-warm-sandboxes.md",
        &read_norm("docs/specs/2026-11-26-v2-warm-sandboxes.md"),
        &["`warm.scope: task`", "`task_ended`, `volume_erased`", "`managed_volume.holder_warm_id`"],
    );
    assert_mentions(
        "docs/specs/2026-12-23-v2-task-workspaces.md",
        &read_norm("docs/specs/2026-12-23-v2-task-workspaces.md"),
        &["No `authz_audit` row is written on a task-end erase", "the warm sweep and the volume sweep are leader duties"],
    );
    assert_mentions(
        "docs/ADMIN-API.md",
        &read_norm("docs/ADMIN-API.md"),
        &["a volume erase raced a warm pod start; retry"],
    );
    assert_mentions(
        "CHANGELOG.md",
        &read_norm("CHANGELOG.md"),
        &["Task-scoped workspaces", "`warm.scope`", "`retain_seconds`", "`0123`", "`KUBECLAW_SANDBOX_WARM_TASK_MAX_SECONDS`", "`kubeclaw_sandbox_warm_waits_total`", "`volume_erased`"],
    );
}

#[test]
fn admin_api_and_changelog_mention_the_feature() {
    assert_mentions(
        "docs/ADMIN-API.md",
        &read_norm("docs/ADMIN-API.md"),
        &[
            "`warm` (optional, absent when not set)",
            "{\"idle_seconds\": 900, \"max_seconds\": 3600}",
            "`approval` also accepts `first_use`",
            "`warm` together with `credentials`",
            "`approval: first_use` without `warm`, with `commands.mode: any`, or with an interpreter",
        ],
    );
    assert_mentions("CHANGELOG.md", &read_norm("CHANGELOG.md"), &["Warm sandboxes", "`deploy/components/warm-sandboxes`", "`first_use`", "`KUBECLAW_SANDBOX_WARM`", "`0083`"]);
}

#[test]
fn project_state_records_the_warm_sandbox_risks() {
    let raw = std::fs::read_to_string(repo_root().join("docs/PROJECT-STATE.md")).expect("PROJECT-STATE.md");
    let doc = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    for n in 362..=368 {
        assert!(raw.lines().any(|l| l.starts_with(&format!("{n}. **"))), "docs/PROJECT-STATE.md has no accepted-risk entry numbered {n}");
    }
    assert_mentions(
        "docs/PROJECT-STATE.md",
        &doc,
        &[
            "the coordinator can exec into any pod of its namespace",
            "outlive a policy loss by about one cache window plus one tick",
            "Warm pods are ownerless",
            "denied `pods/exec` check is cached until restart",
            "orphan rule of `serve` depends on the container runtime",
            "`first_use` approves a command, not its arguments",
            "One call at a time per pod, no queue",
        ],
    );
}

#[test]
fn the_component_overlay_and_deployer_block_are_wired() {
    assert_mentions(
        "deploy/components/warm-sandboxes/kustomization.yaml",
        &read_norm("deploy/components/warm-sandboxes/kustomization.yaml"),
        &["kind: Component", "docs/specs/2026-11-26-v2-warm-sandboxes.md", "ACCEPTED RISK (PROJECT-STATE risk 362)", "- rbac.yaml"],
    );
    assert_mentions(
        "deploy/components/warm-sandboxes/rbac.yaml",
        &read_norm("deploy/components/warm-sandboxes/rbac.yaml"),
        &["name: kubeclaw-coordinator-warm-sandboxes", "resources: [\"pods\"]", "verbs: [\"create\", \"delete\"]", "resources: [\"pods/exec\"]", "verbs: [\"create\", \"get\"]", "kind: ServiceAccount name: coordinator"],
    );
    let overlay = read_norm("e2e/manifests/kustomization.yaml");
    assert_mentions("e2e/manifests/kustomization.yaml", &overlay, &["- ../../deploy/components/warm-sandboxes", "KUBECLAW_SANDBOX_WARM"]);
    assert_mentions("deploy/reference/deployer/deployer-rbac.yaml", &read_norm("deploy/reference/deployer/deployer-rbac.yaml"), &["deploy/components/warm-sandboxes", "\"kubeclaw-coordinator-warm-sandboxes\""]);
    let deployer = read_norm("deploy/reference/deployer/deployer-rbac.yaml");
    assert!(!deployer.contains("resources: [\"pods/exec\"]"), "the deployer must not get pods/exec");
}

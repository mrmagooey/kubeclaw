//! Docs gate for mandatory hook coverage (docs/specs/2026-10-30-v2-mandatory-hook-coverage.md section 6). No cluster: string presence in
//! the shipped docs, whitespace-normalised.
use std::path::PathBuf;
mod support_docs;
use support_docs::{assert_mentions, read_norm};

/// The gap-3 carve-out, word for word, in the author guide, INSTALL and ADMIN-API (spec 4.6).
const CARVE_OUT: &str = "A mandatory (`scope: \"all\"`) `kubeclaw.on_turn_reply` guard reviews every model reply. It does not review capability notices (`kubeclaw/notice`): those are capability-authored, sanitised and attributed text that does not pass through `on_turn_reply`.";
/// The anonymous-quota limit and the service-principal limit (pre-flight P6 and P13), in those words in all three docs.
const ANON_QUOTA: &str = "An anonymous sender reaches a guard only if an `llm_turn` quota bucket exists for the anonymous principal or the channel instance; otherwise the turn is refused before any hook runs.";
const SVC_OFF: &str = "Disabling or retiring the service principal `svc:<capability>` makes an `all` guard that declares `uses` follow its `on_error`: an open guard is skipped (with a warning in the coordinator log, not visible to the user), a closed guard refuses every covered operation.";
/// The remaining hole, in those words wherever the docs promise coverage (spec 4.10 item 1).
const SERVICE_HOLE: &str = "Service-mode `/mcp` calls (a capability acting as itself) are guarded by `on_tool_call` guards, including `all` guards, as the capability's service principal `svc:<capability>` with no channel, and their results by `on_tool_result` guards. What stays open: a capability's own guard never guards its own calls or their results; a guard's `ask` is refused, because a service call has nobody to ask; a guard's notice on a nested result is dropped; no `/v1/messages` guard sees a service call; `KUBECLAW_GATEWAY_SERVICE_GUARDS=off` restores the old skip for both phases; and a guard's own chain of `/mcp` calls is bounded (hop limit 2, `guard_chain_too_deep`, and a guard must call through the delegation it was handed or is refused `guard_hops_required`).";

#[test]
fn the_author_guide_documents_mandatory_scope() {
    let doc = read_norm("docs/capability-author-guide.md");
    assert_mentions(
        "capability-author-guide.md",
        &doc,
        &[
            "## 5n-4. Mandatory scope: `hook_config.scope`",
            "`scope: \"all\"` runs the guard for every principal on every channel instance",
            "It is never a user-mode delegation and never the user's credentials",
            "(`400`, code `mandatory_guard_user_credentials`)",
            "needs the `admin admin:roles` grant",
            "`403 escalation_refused`",
            "`admin registry hook scope all set`",
            "is shown to the `on_tool_call` guards (5n-4)",
            "reach the calling capability in that text, as the model sees them on the turn path",
            "is the test-only writer (enabled only with `KUBECLAW_ALLOW_SEED_FIXTURE=1`); it writes capability rows directly and is exempt from the `admin:roles` check",
            "`turn_kind: \"gateway\"`",
            "A hook with `scope: all` is not decided by grants at all.",
            "An `all` `kubeclaw.on_tool_result` guard reviews a background task's RESULT text, not the output file",
            SERVICE_HOLE,
            CARVE_OUT,
            ANON_QUOTA,
            SVC_OFF,
        ],
    );
}

#[test]
fn install_documents_mandatory_scope_the_recipe_and_the_holes() {
    let doc = read_norm("docs/INSTALL.md");
    assert_mentions(
        "INSTALL.md",
        &doc,
        &[
            "- **Mandatory scope.**",
            "- **Recipe: review every reply.**",
            "- **What mandatory does not cover.**",
            "An `all` guard writes no `capability:<name>` row",
            "A hook with `scope: all` is not affected by grants.",
            "`403 escalation_refused`",
            "`400 mandatory_guard_user_credentials`",
            "`seed-e2e-fixture` (the env-gated test-only writer, exempt from the `admin:roles` check)",
            "user-mode `/mcp` capability tool call is guarded too",
            "every model reply of every user is then held until the guard answers",
            SERVICE_HOLE,
            CARVE_OUT,
            ANON_QUOTA,
            SVC_OFF,
        ],
    );
}

#[test]
fn admin_api_and_the_server_guide_document_the_member_the_refusals_and_the_warnings() {
    assert_mentions(
        "ADMIN-API.md",
        &read_norm("docs/ADMIN-API.md"),
        &[
            "`on_tool_call` accepts only `budget_secs`, `on_error` and `scope`",
            "**`hook_config.scope` (mandatory guards).**",
            "require `admin admin:roles` as well as `admin:capabilities`",
            "`mandatory_guard_user_credentials`",
            "hook {hook} is mandatory for all principals, including anonymous and unverified-channel senders",
            "admin registry hook scope all set",
            SERVICE_HOLE,
            CARVE_OUT,
            ANON_QUOTA,
            SVC_OFF,
        ],
    );
    assert_mentions(
        "capability-server-guide.md",
        &read_norm("docs/capability-server-guide.md"),
        &["**Mandatory guards.**", "a delegation as your own service principal `svc:<your name>`", "you never receive user credentials"],
    );
}

#[test]
fn the_legacy_wording_other_tests_pin_is_still_there_and_the_false_claims_are_gone() {
    assert_mentions(
        "INSTALL.md",
        &read_norm("docs/INSTALL.md"),
        &[
            "A guard runs only for principals that hold `invoke capability:<name>`",
            "bind a guard capability to every principal",
            "Narrowing a principal from `capability:<name>` to `capability:<name>/<tool>` removes that capability's guard and lifecycle hooks for them, including over its own tool output; bind guards at capability level.",
        ],
    );
    let author = read_norm("docs/capability-author-guide.md");
    assert!(!author.contains("a turn-path-only control"), "the gap-1 limit no longer holds");
    assert!(!author.contains("The workload gateway is not guarded by `on_tool_call`"));
    let install = read_norm("docs/INSTALL.md");
    assert!(!install.contains("turn-path-only"), "INSTALL still calls the argument guard turn-path-only");
    assert!(!install.contains("mandatory coverage is a later item"));
    let state = read_norm("docs/PROJECT-STATE.md");
    assert!(!state.contains("a known bypass handed to gap 6"));
    assert_mentions("PROJECT-STATE.md", &state, &["(the `capability_manifest` writer scan) is a tripwire with known blind spots", "the race above can only remove an `all` hook"]);
}

#[test]
fn the_changelog_entry_is_under_0_1_0_and_the_gate_files_list_the_new_stems() {
    let log = read_norm("CHANGELOG.md");
    let at_entry = log.find("Mandatory hook coverage:").expect("entry");
    let at_released = log.find("## [0.1.0]").expect("[0.1.0]");
    let at_unreleased = log.find("## [Unreleased]").expect("[Unreleased]");
    assert!(at_unreleased < at_released && at_released < at_entry, "the entry is under [0.1.0], not [Unreleased]");
    let gate = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("gate");
    let no_cluster = std::fs::read_to_string(gate.join("no-cluster.txt")).unwrap();
    assert!(no_cluster.lines().any(|l| l.trim() == "docs_mandatory_hook_scope"));
    let baseline = std::fs::read_to_string(gate.join("baseline-durations.txt")).unwrap();
    for stem in ["docs_mandatory_hook_scope", "mandatory_hook_scope"] {
        assert!(baseline.lines().any(|l| l.split_whitespace().nth(1) == Some(stem)), "{stem} has a baseline line");
    }
}

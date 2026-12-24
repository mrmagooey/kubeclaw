//! Docs gate for task target scopes (docs/specs/2026-12-24-v2-task-target-scope.md sections 8 to 10 and 12): the start body and its
//! four errors, the broker enforcement and request rules, the upgrade order, the risks and the amended specs. No cluster: string
//! presence in the shipped docs, whitespace-normalised, plus the constants the docs state compared with the source.
mod support_docs;
use support_docs::{
    assert_absent, assert_changelog_mentions, assert_mentions, assert_risk_exists,
    assert_table_row, highest_risk, read_norm, read_raw,
};

const GUIDE: &str = "docs/capability-author-guide.md";
const SERVER_GUIDE: &str = "docs/capability-server-guide.md";
const INSTALL: &str = "docs/INSTALL.md";
const ADMIN: &str = "docs/ADMIN-API.md";
const STATE: &str = "docs/PROJECT-STATE.md";
const SPEC: &str = "docs/specs/2026-12-24-v2-task-target-scope.md";

/// The text between the heading line starting `start` and the next heading line starting `end_marker`.
fn between<'a>(doc: &'a str, start: &str, end_marker: &str) -> &'a str {
    let from = doc
        .find(start)
        .unwrap_or_else(|| panic!("no section {start:?}"));
    let rest = &doc[from + start.len()..];
    &rest[..rest.find(end_marker).unwrap_or(rest.len())]
}

#[test]
fn task_target_scopes_are_documented() {
    let guide = read_norm(GUIDE);
    assert_mentions(
        GUIDE,
        &guide,
        &[
            "`target_scope`",
            "`target_scope_invalid`",
            "`target_scope_required`",
            "`target_scope_conflict`",
            "`target_scope_too_late`",
            "`scoped: true`",
            "`task_id` and `target_scope`",
            "The scope is set once, is shared by all runs of the task and the tasks they create, and cannot be added after an unscoped run",
            "at most 16 targets, at most 32 request rules in all, and 2048 bytes in canonical form",
            "must not contain `.`, `..` or empty segments",
            "**A target scope does not cover** your capability's own pod",
            "a model turn on your capability's task",
            "a Host catalog entry without a `credential_ref`",
            "UDP and ICMP",
            "host names at the network layer",
            "This task's target scope could not be checked, so the call was not started.",
            "The task's credentials are too large to issue, so the call was not started.",
            "This tool needs network access outside the broker, which a task with a target scope may not have on this install; it was not started.",
            "This sandbox is shared with other work and cannot be used in a task with a target scope; it was not started.",
        ],
    );
    assert_mentions(
        SERVER_GUIDE,
        &read_norm(SERVER_GUIDE),
        &["plus `task_id` (a UUID string) and `target_scope` (the canonical scope object), always together"],
    );

    let install = read_norm(INSTALL);
    let section = between(&install, "## Task target scopes", " ## Operating subagents");
    assert_mentions(
        "INSTALL Task target scopes",
        section,
        &[
            "`out_of_scope`",
            "`path_not_allowed`",
            "` scope_root=<the task that holds the scope>`",
            "`kubeclaw_broker_scope_refusals_total{reason,layer}`",
            "`kubeclaw_target_scope_starts_total{outcome}`",
            "`kubeclaw_scoped_calls_refused_total{reason}`",
            "`%2f`, `%5c`, `%2e`, `%00` or `%25` in either hex case, any other `%XX` that decodes to an unreserved character (a letter, a digit, `-`, `.`, `_` or `~`, so `/%61dmin` is refused rather than read as `/admin`), a backslash, an empty segment other than the last (`//`)",
            "is never a CONNECT candidate, whatever the token",
            "`X-HTTP-Method-Override`, `X-HTTP-Method` and `X-Method-Override` are removed",
            "A Host entry without a `credential_ref` verifies no token",
            "Deny wins.",
            "`HEAD`",
            "`destination outside the task target scope`",
            "`request not allowed by entry policy`",
            "`request not allowed by the task target scope`",
            "`hygiene:<kind>`",
            "A scope binds the runs a capability starts after it is set",
            "refused permanently",
            "The CHECK on `task.target_scope` bounds the stored text at 4096 bytes",
            "Ports are always explicit in the canonical form",
            "including the descriptor's `path_prefix`",
        ],
    );
    assert_mentions(
        "INSTALL upgrade",
        &install,
        &[
            "### Upgrading to task target scopes (migration 0125)",
            "Upgrade the broker everywhere first",
            "Only then write `requests` into catalog entries",
            "Do the full stop of the coordinators",
            "`0125_task_target_scope.sql`",
            "`task_target_scope_immutable`",
            "`out_of_scope` (a task with a target scope reached a destination outside it) and `path_not_allowed`",
        ],
    );
    // The upgrade steps stay in their order.
    let up = between(
        &install,
        "### Upgrading to task target scopes (migration 0125)",
        " ### ",
    );
    let pos = |needle: &str| {
        up.find(needle)
            .unwrap_or_else(|| panic!("upgrade text lost {needle:?}"))
    };
    assert!(
        pos("(1) Upgrade the broker everywhere first") < pos("(2) Only then write `requests`")
            && pos("(2) Only then write `requests`")
                < pos("(3) Do the full stop of the coordinators")
            && pos("(3) Do the full stop of the coordinators")
                < pos("(4) Register capabilities with `scoped: true`"),
        "the upgrade order is broker, catalog requests, coordinators, scoped capabilities"
    );

    let admin = read_norm(ADMIN);
    assert_mentions(
        ADMIN,
        &admin,
        &[
            "`out_of_scope` (a task with a target scope reached outside it)",
            "`path_not_allowed` (a request rule of a catalog entry or of the task target scope refused the method or path)",
            "\"scoped\": true}",
            "`400 target_scope_required`",
        ],
    );
    assert_absent(INSTALL, &install, &["A thirteenth value, `network_policy`"]);
}

#[test]
fn changelog_state_risks_and_specs_record_the_feature() {
    let raw = read_raw(STATE);
    let highest = highest_risk(&raw);
    assert!(
        highest >= 562,
        "PROJECT-STATE lost a risk: the highest is {highest}"
    );
    for n in 550..=562 {
        assert_risk_exists(n);
        let line = raw
            .lines()
            .find(|l| l.starts_with(&format!("{n}. **")))
            .unwrap_or_else(|| panic!("no risk {n}"));
        assert!(
            line.contains("(task target scopes)"),
            "risk {n} must name the feature: {line}"
        );
    }
    assert_table_row(
        STATE,
        &raw,
        "| **Task target scopes (per-task target scope, catalog request rules, scoped tokens)** |",
    );
    let state = read_norm(STATE);
    assert_mentions(
        STATE,
        &state,
        &[
            "highest migration `0125`",
            "`0125_task_target_scope.sql`",
            "highest accepted risk 562",
            "risks 550 to 562",
            "`KUBECLAW_TASK_NETWORK_POLICIES`",
            "`KUBECLAW_TASK_NETWORK_POLICY_DENY_CIDRS`",
            "`kc-task-<root>`",
            SPEC,
            "Tasks the capability's own turns created earlier stay unscoped and are not scoped retroactively",
            "refused permanently",
        ],
    );
    assert_changelog_mentions(&[
        "`target_scope`",
        "`0125_task_target_scope.sql`",
        "`out_of_scope`",
        "`kubeclaw_broker_scope_refusals_total",
    ]);
    let changelog = read_norm("CHANGELOG.md");
    let unreleased = between(&changelog, "## [Unreleased]", " ## [");
    assert_mentions(
        "CHANGELOG [Unreleased]",
        unreleased,
        &[
            "Task target scopes (",
            "Catalog `requests`",
            "`scoped: true`",
            "`DelegationClaims` and the broker token mints take a scope claim",
            "Upgrade order: the broker first, then catalog `requests`, then a full stop of the coordinators",
        ],
    );
    for spec in [
        "docs/specs/2026-12-19-v2-envoy-egress.md",
        "docs/specs/2026-12-20-v2-egress-path-rules-draft.md",
        "docs/specs/2026-12-22-v2-capability-background-runs.md",
    ] {
        assert_mentions(
            spec,
            &read_norm(spec),
            &["Amended by `docs/specs/2026-12-24-v2-task-target-scope.md`"],
        );
    }
    assert_mentions(
        SPEC,
        &read_norm(SPEC),
        &["path must not contain ., .. or empty segments"],
    );
}

#[test]
fn the_constants_the_docs_state_match_the_source() {
    let scope = read_raw("crates/broker/src/scope.rs");
    for needle in [
        "const MAX_TARGETS: usize = 16;",
        "const MAX_PORT_ENTRIES: usize = 8;",
        "const MAX_SCOPE_RULES: usize = 32;",
        "const MAX_CANONICAL_BYTES: usize = 2048;",
        "const DEFAULT_PORTS: [u16; 2] = [80, 443];",
    ] {
        assert!(
            scope.contains(needle),
            "scope.rs changed ({needle}): update the docs"
        );
    }
    assert!(
        read_raw("crates/broker/src/token.rs")
            .contains("pub const SCOPED_TOKEN_MAX_BYTES: usize = 16 * 1024;"),
        "the scoped token ceiling changed: update the docs"
    );
    let migration = read_raw("crates/store/migrations/0125_task_target_scope.sql");
    assert!(
        migration.contains("octet_length(target_scope::text) <= 4096")
            && migration.contains("task_target_scope_immutable")
            && migration.contains("task_target_scope_root_idx"),
        "migration 0125 changed: update the docs"
    );
    let requests = read_raw("crates/broker/src/decision/requests.rs");
    for kind in [
        "encoded_separator",
        "backslash",
        "empty_segment",
        "too_deep",
        "dot_dot",
        "encoded_unreserved",
    ] {
        assert!(
            requests.contains(&format!("\"{kind}\"")),
            "hygiene kind {kind} is gone: update the docs"
        );
    }
    let install = read_norm(INSTALL);
    for kind in [
        "`encoded_separator`",
        "`backslash`",
        "`empty_segment`",
        "`too_deep`",
        "`dot_dot`",
        "`encoded_unreserved`",
    ] {
        assert!(
            install.contains(kind),
            "INSTALL lost the hygiene kind {kind}"
        );
    }
}

#[test]
fn per_task_network_policies_are_documented() {
    let install = read_norm(INSTALL);
    let section = between(
        &install,
        "## Per-task network policies",
        " ## Operating subagents",
    );
    assert_mentions(
        "INSTALL Per-task network policies",
        section,
        &[
            "KubeClaw writes `kc-task-*` policies",
            "`KUBECLAW_TASK_NETWORK_POLICIES`",
            "`KUBECLAW_TASK_NETWORK_POLICY_DENY_CIDRS`",
            "`KUBECLAW_TASK_NETWORK_POLICIES=true needs KUBECLAW_TASK_NETWORK_POLICY_DENY_CIDRS`",
            "`kc-task-<root>`",
            "`kc-task-<root>-dns`",
            "`kubeclaw.io/task-scope`",
            "`kubeclaw.io/scope-hash`",
            "`kubeclaw-coordinator-task-network-policies`",
            "deploy/components/task-network-policies",
            "deploy/reference/task-network-policy-admission.yaml",
            "ACCEPTED RISK",
            "`ipBlock`",
            "`endPort`",
            "`except`",
            "only `kubeclaw.io/egress-profile`",
            "`169.254.0.0/16`",
            "`0.0.0.0/8`",
            "`fd00:ec2::254/128`",
            "`0.0.0.0/0`",
            "not been evaluated against a real API server",
            "set by the leader's sweep only",
            "ignores `except`",
            "The task's network rules could not be applied, so the tool was not started.",
            "The task's target scope no longer fits the operator's network rules; the tool was not started.",
            "cidr target 10.20.30.5/32 lies inside a range the operator keeps out of task scopes",
            "`policy_failed`",
            "`target_denied`",
            "`kubeclaw_task_network_policy_ops_total{op,outcome}`",
            "`kubeclaw_task_network_policies_active`",
            "broker and `restricted-dns` only",
            "fail safe",
            "trusts the hash annotation",
            "rolling restart",
            "the sweep does nothing",
            "never re-runs the deny and ensure checks",
            "ports of the DNS policy are not checked",
            "least-privilege",
            "TCP only",
            "canary",
            "conversation warm sandbox",
        ],
    );
    assert_mentions(
        "INSTALL egress profile section",
        &install,
        &["never creates or edits a NetworkPolicy that selects a profile label"],
    );
    let metrics = read_norm(INSTALL);
    for row in [
        "| `kubeclaw_task_network_policy_ops_total{op,outcome}` | counter |",
        "| `kubeclaw_task_network_policies_active` | gauge |",
    ] {
        assert!(metrics.contains(row), "INSTALL metric table lost {row}");
    }
    assert_mentions(
        "INSTALL component list",
        &install,
        &["`task-network-policies` (RBAC only"],
    );
    assert_mentions(
        "CHANGELOG [Unreleased]",
        between(&read_norm("CHANGELOG.md"), "## [Unreleased]", " ## ["),
        &[
            "`KUBECLAW_TASK_NETWORK_POLICIES`",
            "`KUBECLAW_TASK_NETWORK_POLICY_DENY_CIDRS`",
            "`kc-task-<root>`",
            "`deploy/components/task-network-policies`",
            "`kubeclaw_task_network_policy_ops_total{op,outcome}`",
            "`kubeclaw_task_network_policies_active`",
        ],
    );
    assert_mentions(
        "egress profiles spec",
        &read_norm("docs/specs/2026-10-26-v2-egress-profiles.md"),
        &["Amended by `docs/specs/2026-12-24-v2-task-target-scope.md`"],
    );
    assert_mentions(
        GUIDE,
        &read_norm(GUIDE),
        &["depends on the operator's per-task network policy gate"],
    );
    let state = read_norm(STATE);
    assert_mentions(
        STATE,
        &state,
        &[
            "profile pods are allowed with a per-task policy",
            "a conversation-scoped warm sandbox of network `profile` is refused in both states",
        ],
    );
    let doctests = read_norm("docs/DOC-TESTS.md");
    assert!(
        doctests.contains("docs_task_target_scope.rs")
            && doctests.contains("per-task network polic"),
        "DOC-TESTS.md must list the per-task network policy pins"
    );
}

#[test]
fn the_policy_names_and_texts_the_docs_state_match_the_source() {
    let scope = read_raw("crates/coordinator/src/turn/scope.rs");
    for text in [
        "The task's network rules could not be applied, so the tool was not started.",
        "The task's target scope no longer fits the operator's network rules; the tool was not started.",
    ] {
        assert!(scope.contains(text), "turn/scope.rs changed ({text}): update the docs");
    }
    let ops = read_raw("crates/coordinator/src/jobs/k8s/scope_policy_ops.rs");
    for name in [
        "kubeclaw_task_network_policy_ops_total",
        "kubeclaw_task_network_policies_active",
    ] {
        assert!(ops.contains(name), "{name} is gone: update the docs");
    }
    assert!(
        read_raw("crates/coordinator/src/gateway/agent_runs.rs")
            .contains("lies inside a range the operator keeps out of task scopes"),
        "the start refusal text changed: update the docs"
    );
    let policy = read_raw("crates/coordinator/src/jobs/k8s/scope_policy.rs");
    for needle in [
        "pub const ANNOTATION_HASH: &str = \"kubeclaw.io/scope-hash\";",
        "pub const LABEL_SCOPE: &str = \"kubeclaw.io/task-scope\";",
        "pub const LABEL_SCOPE_POLICY: &str = \"kubeclaw.io/task-scope-policy\";",
        "pub const LABEL_SCOPE_DNS: &str = \"kubeclaw.io/task-scope-dns\";",
    ] {
        assert!(
            policy.contains(needle),
            "scope_policy.rs changed ({needle}): update the docs"
        );
    }
    let role = read_raw("deploy/components/task-network-policies/rbac.yaml");
    assert!(
        role.contains("kubeclaw-coordinator-task-network-policies"),
        "the component's Role name changed: update the docs"
    );
}

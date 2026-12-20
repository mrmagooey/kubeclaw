//! Docs gate for active mode (docs/specs/2026-12-11-v2-coordinator-ha.md, HA R11 Task 22): INSTALL describes the enabling, the
//! requirements, the full stop, the drain, the release rule, the Postgres restart, the connection rule and the per-coordinator
//! differences, with the values the code and the components carry. No cluster: string presence in the shipped files,
//! whitespace-normalised.
mod support_docs;
use support_docs::{assert_absent, assert_mentions, read_norm};

#[test]
fn install_documents_enabling_and_the_requirements() {
    assert_mentions(
        "docs/INSTALL.md",
        &read_norm("docs/INSTALL.md"),
        &[
            "### Running several coordinators (active mode)",
            "`deploy/components/coordinator-ha`",
            "`replicas: 3`",
            "`maxSurge: 1` and `maxUnavailable: 0`",
            "`terminationGracePeriodSeconds: 165`",
            "`coordinator.ha.enabled=true`",
            "`coordinator.ha.drainSeconds`",
            "`coordinator.extraEnv` refuses `KUBECLAW_COORDINATOR_MODE`, `KUBECLAW_COORDINATOR_DRAIN_SECONDS` and `KUBECLAW_POD_IP`",
            "`poddisruptionbudgets` `get, create, patch`",
            "`maxUnavailable: 1`",
            "A session-mode connection to Postgres",
            "No listener TLS.",
            "`KUBECLAW_LISTENER_TLS_CERT_FILE` or `KUBECLAW_LISTENER_TLS_KEY_FILE` set with `KUBECLAW_COORDINATOR_MODE=active` exits 70",
            "`KUBECLAW_POD_IP`.** Unset or empty exits 70",
            "A CNI that enforces NetworkPolicy.",
            "`x-kubeclaw-forward-to`",
            "`421 not_owner`",
            "there is no mutual TLS between coordinators",
        ],
    );
}

#[test]
fn install_documents_the_full_stop_the_drain_and_the_release_rule() {
    assert_mentions(
        "docs/INSTALL.md",
        &read_norm("docs/INSTALL.md"),
        &[
            "Switching modes is a full stop, and the coordinators enforce it.",
            "`waiting for a full stop: a single-mode coordinator is running; scale to 0 before switching modes`",
            "`waiting for a full stop: active-mode coordinators are running; scale to 0 before switching modes`",
            "do not start the new mode while any old pod still exists",
            "`KUBECLAW_COORDINATOR_DRAIN_SECONDS` (`0..=600`, default `120` in active mode)",
            "at least the drain plus 45 s (165 s by default; the fixed shutdown tail is 28 s",
            "`503 draining`",
            "`unavailable(\"draining\")`",
            "stored `queued` and a peer runs it",
            "wait in the database for the next start",
            "answers busy: retry, a peer serves it",
            "ends the process at once with exit code 130",
            "`KUBECLAW_COORDINATOR_DRAIN_SECONDS is ignored in single mode`",
            "up to the drain window while that pod finishes its turns",
            "Releases: stop or roll.",
            "`waiting for a full stop: this release carries a migration; scale the coordinator to 0, apply, scale up`",
            "`the database schema N is newer than this binary (M): run the newer image or restore the database`",
            "`CHANGELOG.md` marks every release `stop` or `roll`",
            "A Postgres restart or failover takes every coordinator down.",
            "every replica exits with code 70",
            "Every running turn is resumed after the restart and so spends one resume",
        ],
    );
}

#[test]
fn install_documents_connections_and_what_differs_between_coordinators() {
    assert_mentions(
        "docs/INSTALL.md",
        &read_norm("docs/INSTALL.md"),
        &[
            "**`max_connections` of Postgres (or of the session-mode pooler's server side) must be at least N x (pool + 5) + 10**",
            "Three replicas at the default are 3 x 15 = 45",
            "up to 2N coordinators can be connected at once",
            "6 x (10 + 5) + 10 = 100",
            "`kubeclaw-readiness`",
            "`kubeclaw-instance-lock`",
            "`kubeclaw-leader`",
            "`kubeclaw-signal-bus`",
            "`kubeclaw-lock-probe`",
            "`SELECT application_name, count(*) FROM pg_stat_activity GROUP BY 1 ORDER BY 1;`",
            "the effective limit is N x the setting",
            "at most N - 1 coordinators' worth of concurrent estimates",
            "The unfiltered stream (`GET /v1/activity/events` with no `turn`) shows only the events of the coordinator that served it",
            "orders ended entries by `ended_at` in active mode and by `started_at` in single mode",
            "answer 404 on a coordinator that does not hold it",
            "Side effects are not fenced.",
            "`503 owner_unavailable`",
            "`sum(kubeclaw_coordinator_leader) == 0`",
            "`kubeclaw_peer_reachable == 0`",
            "`sent` tombstone row in `channel_outbound` for 7 days",
            "the coordinator closes the session with gRPC `unauthenticated` and fails closed",
            "the internal `approval_ack_wait` is unused",
            "`lock_timeout`",
        ],
    );
}

#[test]
fn install_has_the_env_rows_and_the_series_and_keeps_the_hooks_hidden() {
    let install = read_norm("docs/INSTALL.md");
    assert_mentions(
        "docs/INSTALL.md",
        &install,
        &[
            "| `KUBECLAW_COORDINATOR_MODE` | `single` |",
            "| `KUBECLAW_COORDINATOR_DRAIN_SECONDS` | `120` in active mode |",
            "| `KUBECLAW_COORDINATOR_LEADER_POLL_MS` | `2000` |",
            "| `KUBECLAW_COORDINATOR_PEER_CONNECT_MS` | `2000` |",
            "| `KUBECLAW_POD_IP` | unset; **required** in active mode |",
            "`reason` `not_live`, `fenced` or `wrong_instance`",
            "`kubeclaw_signal_bus_probe_failures_total`",
            "`kubeclaw_signal_bus_probe_send_failures_total`",
            "`kubeclaw_signal_bus_probe_roundtrip_seconds`",
            "Single mode only: it is 0 on every active-mode coordinator",
        ],
    );
    assert_absent(
        "docs/INSTALL.md",
        &install,
        &[
            "KUBECLAW_UNSTABLE_",
            "KUBECLAW_COORDINATOR_SIGNAL_POLL_MS",
            "KUBECLAW_UNSTABLE_ALLOW_ACTIVE",
        ],
    );
}

#[test]
fn the_values_the_docs_state_are_the_ones_the_component_and_the_chart_carry() {
    let component = read_norm("deploy/components/coordinator-ha/kustomization.yaml");
    assert_mentions(
        "coordinator-ha kustomization",
        &component,
        &[
            "value: 3",
            "maxSurge: 1",
            "maxUnavailable: 0",
            "value: 165",
            "value: active",
            "value: \"120\"",
        ],
    );
    assert_mentions(
        "coordinator-ha pdb",
        &read_norm("deploy/components/coordinator-ha/pdb.yaml"),
        &["maxUnavailable: 1"],
    );
    assert_mentions(
        "deployer rbac",
        &read_norm("deploy/reference/deployer/deployer-rbac.yaml"),
        &[
            "poddisruptionbudgets",
            "verbs: [\"get\", \"create\", \"patch\"]",
        ],
    );
    assert_mentions(
        "chart README",
        &read_norm("charts/kubeclaw/README.md"),
        &[
            "`coordinator.ha.enabled`",
            "`coordinator.ha.replicas`",
            "`coordinator.ha.drainSeconds`",
            "plus 45",
        ],
    );
}

#[test]
fn admin_api_describes_active_mode_activity_the_probe_bodies_and_the_codes() {
    assert_mentions(
        "docs/ADMIN-API.md",
        &read_norm("docs/ADMIN-API.md"),
        &[
            "every coordinator answers the list from the stored turn rows",
            "In active mode ended entries are ordered by `ended_at`; in single mode by `started_at`",
            "is sent on to the coordinator that runs the turn",
            "The **unfiltered** stream (no `turn`) shows only the events of the coordinator that served it",
            "`draining`",
            "`starting: waiting for a full stop: this release carries a migration; scale the coordinator to 0, apply, scale up`",
            "`starting: waiting for a full stop: a single-mode coordinator is running; scale to 0 before switching modes`",
            "`starting: waiting for a full stop: active-mode coordinators are running; scale to 0 before switching modes`",
            "| `not_owner` | 421 | - | active mode only:",
            "`x-kubeclaw-forward-to`",
            "| `owner_unavailable` | 503 | 2 s | active mode only:",
        ],
    );
}

#[test]
fn project_state_changelog_and_the_guides_describe_active_mode() {
    assert_mentions(
        "docs/PROJECT-STATE.md",
        &read_norm("docs/PROJECT-STATE.md"),
        &[
            "| **Active mode (coordinator HA R11)** |",
            "169. **Slots and ordering: the database holds them in active mode",
            "390. **Activity buffers are per process; a restart loses every buffer.**",
            "503. **Side effects outside Postgres are not fenced",
            "512. **Usage budgets can overshoot across coordinators",
        ],
    );
    let changelog = read_norm("CHANGELOG.md");
    assert_mentions(
        "CHANGELOG.md",
        &changelog,
        &[
            "Release type: stop (migrations 0113 to 0119).",
            "Release type: stop (migration 0113).",
            "Release type: stop (migrations 0114 and 0115).",
            "Release type: stop (migration 0116).",
            "Release type: stop (migrations 0117 and 0118).",
            "Release type: roll (no migration).",
            "Every migration from 0113 on is a `stop` release",
            "refuses `KUBECLAW_COORDINATOR_MODE`, `KUBECLAW_COORDINATOR_DRAIN_SECONDS` and `KUBECLAW_POD_IP` in `coordinator.extraEnv`",
            "`KUBECLAW_UNSTABLE_ALLOW_ACTIVE`, the hidden variable that gated",
        ],
    );
    assert_mentions(
        "CHANGELOG.md [Unreleased]",
        &changelog,
        &["## [Unreleased] ### Added - Operator change (broker, opt-in): an Envoy data plane"],
    );
    assert_mentions(
        "docs/capability-author-guide.md",
        &read_norm("docs/capability-author-guide.md"),
        &[
            "**A coordinator failover looks like a restart.**",
            "the turn is resumed by another coordinator from its stored transcript",
        ],
    );
}

#[test]
fn the_gate_documents_the_ha_run_replacing_shard_2() {
    assert_mentions(
        "e2e/gate.sh",
        &read_norm("e2e/gate.sh"),
        &[
            "THE HA GATE RUN (HA-D28)",
            "It REPLACES shard 2",
            "names them in the \"dropped (fixture-less profile ...)\" line",
            "the stems of gate/single-coordinator.txt are dropped and named in the \"dropped (HA profile ...)\" line",
            "`replica_*` stems",
        ],
    );
}

// e2e/tests/task_target_scope.rs
//
// Per-task target scope and catalog request rules against a real cluster
// (docs/specs/2026-12-24-v2-task-target-scope.md section 11.3, the Part 1 cases).
//
//   * `scoped_run_in_scope_ok_and_out_of_scope_refused`: the echo capability's `start_scoped_run` tool starts a background run of a capability
//     task with a `target_scope` naming the echo upstream only; its script calls `scope_get` (entry `echo-credentialed`, the upstream the scope
//     names), which is answered. A second run of the same task, started without a scope, inherits it; its script calls `scope_get_other`
//     (entry `scope-other`, a second host), which the broker refuses with `out_of_scope`, listed in the egress events for the run and carried
//     as the fixed note in the run's result. Both facts are read from `agent_run.result_preview`, which outlives the run (the run's
//     transcript is deleted when it ends). An unscoped turn calling `scope_get_other` is answered (the refusal comes from the scope).
//   * `catalog_path_rules_refuse_with_path_not_allowed`: one catalog entry (`echo-rules`) allows only `GET /get` and `POST /post`. A GET of
//     `/get` is answered; a GET of `/post` (a method the rule does not allow) and a GET of `/get%2Fx` (an encoded slash) are refused with
//     `path_not_allowed`, in the egress events and in the broker's audit line, which never carries the path.
//
//   * `raw_connect_from_a_scoped_profile_pod_stays_in_scope` (Part 2, needs the gate and a CNI that enforces `ipBlock`): with
//     `KUBECLAW_TASK_NETWORK_POLICIES=true` (the test applies a temporary overlay layer, then restores the profile's overlay), a scoped run
//     whose scope holds a `cidr` target calls a profile-bound tool. The pod is labelled with the task scope, not the profile, so the
//     coordinator's `kc-task-<root>` policy is the only rule that opens its direct connections: a direct request inside the `cidr` is answered,
//     a direct request outside it (to an HTTP neighbour that an unscoped profile call does reach) fails at the connect, and a broker call to the in-scope host
//     still works, from the same scoped profile pod.
//   * `policy_removed_after_the_task_ends`: `kc-task-<root>` exists while the task runs and is gone within one sweep interval after the task is
//     cancelled.
//
//   * `a_cidr_scope_outside_the_allow_list_is_refused_and_leaves_no_policy` (gate on, no fixture, no connection): a start whose scope holds a
//     `cidr` target outside `KUBECLAW_TASK_NETWORK_POLICY_ALLOW_CIDRS` answers 400 `target_scope_invalid` with the allow-list text, stores no
//     run and leaves no per-task policy; a start inside the listed range is accepted; with an empty list the same start is refused.
//   * `narrowing_the_allow_list_removes_the_policy_of_a_running_engagement` (needs the fixture and Cilium): the sweep deletes the policy of
//     a running task once the list no longer covers its target, and a further call is refused with the fixed text.
//   * `a_scoped_run_is_offered_only_exact_capability_names` (no gate): under a target scope a profile's `*` selects no capability tool; a
//     profile naming `echo__echo` is offered it; the same profile without a scope is offered it too.
//
// The gate cases set the allow-list on the coordinator Deployment through the same temporary overlay as the gate itself (the fixture's `/32`
// for the two cases that dial the fixture, a documentation range for the refusal cases) and restore the profile's overlay on drop. The
// cases that dial the fixture need Cilium and the host fixture; the refusal cases and the exact-name case dial nothing and do not depend on
// the data plane.
//
// The test process plays the model's user through a channel-http adapter. fake-llm scripts the model: `CALL_TOOL:<name>:<json>` makes a turn call a
// tool, and a run's task text is its script (`CALL_TOOLS:[..]`).
//
// The gate cases (Part 2) take the deny list from the broker Deployment's `KUBECLAW_INTERNAL_RANGES` (the cluster's pod and service ranges),
// so the fixture target stays outside it. They need the host fixture `range-target-ext` and skip, saying so, on a fixture-less profile or a CNI
// other than Cilium. They have run and passed on a Cilium cluster with the Envoy egress data plane; other CNIs are untested.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` (or cluster-refresh.sh) with the images rebuilt from this branch (migration 0125, the
// coordinator, the broker, capability-echo's `start_scoped_run`) and the catalog patch applied (entries `echo-rules` and `scope-other`; the
// broker and the coordinator read the catalog at start). Run with `--test-threads=1`. Not run on a host without a cluster: this file is
// compiled only there.
mod support;

use std::sync::Mutex;
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use support::*;

static SERIAL: Mutex<()> = Mutex::new(());

const CHANNEL: &str = "tts-http";
const USER: &str = "tts-user";
const NATIVE_USER: &str = "e2e-user";
const ADMIN: &str = "tts-admin";
const ADMIN_PW: &str = "tts-admin-password-1";
const ECHO_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";
const IMAGE: &str = "tool-http-get:e2e";
/// The tool whose entry the scope names, the tool whose entry it does not, and the tool over the entry with request rules.
const IN_SCOPE_TOOL: &str = "scope_get";
const OTHER_TOOL: &str = "scope_get_other";
const RULES_TOOL: &str = "rules_get";
/// The tool bound to the operator profile `e2e-scoped` (e2e/manifests/egress-profiles.yaml): its pod runs under a coordinator-written
/// per-task policy when the run is scoped and the gate is on.
const PROFILE_TOOL: &str = "scoped_get";
const PROFILE: &str = "general";
/// The two profiles of the exact-name case: one selects with `*`, one names the capability tool; both sit under the echo ceiling.
const STAR_PROFILE: &str = "tts_star";
const EXACT_PROFILE: &str = "tts_exact";
/// The echo capability's ordinary tool, as the model sees it.
const ECHO_TOOL: &str = "echo__echo";
/// The host of the echo upstream: the one target of the scope.
const UPSTREAM_HOST: &str = "echo-upstream.kubeclaw-e2e.svc.cluster.local";
/// The Secret that hands the echo pod its own service token (read by `start_scoped_run` from the pod environment).
const TOKEN_SECRET: &str = "echo-service-token";
/// The fixed note the coordinator appends to a refused call's result (the phrases of `egress_tag`).
const OUT_OF_SCOPE_NOTE: &str = "destination outside the task's target scope";
const PATH_NOTE: &str = "request not allowed by path rules";
/// Every parent external id of this suite starts with this (the cleanup keys on it).
const EXT_PREFIX: &str = "tts-";
const BUDGET: Duration = Duration::from_secs(120);
/// The plain-HTTP host fixture inside the scope's `cidr` (`cluster-up.sh`: range-target-ext, go-httpbin on 18080).
const FIXTURE_IP: &str = "192.168.58.10";
const FIXTURE_PORT: u16 = 18080;
/// The HTTP neighbour outside the scope: the in-cluster echo-upstream Service at its pinned ClusterIP (e2e/manifests/echo-upstream.yaml),
/// port 8080. It is a real HTTP listener, so a failed request to it can only come from the network. Only the profile-labelled operator
/// policy `e2e-scoped-egress` opens it (by pod selector), never the scope's `cidr` policy.
const NEIGHBOUR_URL: &str = "http://10.96.0.60:8080/get";
/// One sweep interval (`task::scope_policy_sweep::EVERY`) plus slack for the leader tick and the API round trip.
const SWEEP_WAIT: Duration = Duration::from_secs(30 + 60);

/// Removes this suite's tasks, tools and conversations, pass or fail. Children first (they reference the parent), then parents, then
/// conversations (deleting a conversation cancels its running tasks through a trigger, which a cleanup should not leave behind).
struct Cleanup;

impl Cleanup {
    fn sweep() {
        if let Err(e) = kubectl(&[
            "-n",
            NAMESPACE,
            "delete",
            "secret",
            TOKEN_SECRET,
            "--ignore-not-found",
        ]) {
            eprintln!("task_target_scope cleanup failed (delete secret): {e:#}");
        }
        if let Err(e) = kubectl(&[
            "-n",
            NAMESPACE,
            "delete",
            "networkpolicy",
            "-l",
            "kubeclaw.io/task-scope",
            "--ignore-not-found",
        ]) {
            eprintln!("task_target_scope cleanup failed (delete networkpolicies): {e:#}");
        }
        for sql in [
            format!("DELETE FROM task WHERE source = 'agent' AND parent_task_id IN (SELECT id FROM task WHERE external_id LIKE '{EXT_PREFIX}%')"),
            format!("DELETE FROM task WHERE external_id LIKE '{EXT_PREFIX}%'"),
            format!("DELETE FROM conversation WHERE channel_instance_id = '{CHANNEL}'"),
            format!("DELETE FROM tool_manifest WHERE name IN ('{IN_SCOPE_TOOL}', '{OTHER_TOOL}', '{RULES_TOOL}', '{PROFILE_TOOL}')"),
            format!("DELETE FROM agent_profile WHERE name IN ('{STAR_PROFILE}', '{EXACT_PROFILE}')"),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("task_target_scope cleanup failed ({sql}): {e:#}");
            }
        }
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        Cleanup::sweep();
    }
}

struct TempFile(std::path::PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// The seeded cluster state of one test. Field order is drop order: the adapter stops before its port-forward, the cleanup runs last.
/// The profile's overlay with the gate switched on, applied for one test and re-applied without it on drop (the shared manifests keep the
/// gate off). The deny list is the broker's `KUBECLAW_INTERNAL_RANGES`, read live.
struct GateOverlay {
    overlay: &'static str,
}

impl GateOverlay {
    /// Switches the gate on with `allow` as the allow-list (a comma-separated list of ranges, possibly empty) and waits for the coordinator.
    fn apply(allow: &str) -> Result<GateOverlay> {
        let overlay = ensure_overlay_matches_live_mode()?;
        let guard = GateOverlay { overlay };
        guard.reapply(allow)?;
        Ok(guard)
    }

    /// Renders the profile's overlay with the gate on and `allow` as the allow-list, applies it and waits for the coordinator to roll.
    fn reapply(&self, allow: &str) -> Result<()> {
        let ranges = internal_ranges()?;
        let id = format!("task-scope-gate-{}", std::process::id());
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(&id);
        std::fs::create_dir_all(&dir)?;
        let layer = layer_of(self.overlay)?;
        let rel = layer
            .strip_prefix("e2e/")
            .context("the profile overlay lives under e2e/")?;
        let patch = [
            "KUBECLAW_TASK_NETWORK_POLICIES",
            "KUBECLAW_TASK_NETWORK_POLICY_DENY_CIDRS",
            "KUBECLAW_TASK_NETWORK_POLICY_ALLOW_CIDRS",
        ]
        .iter()
        .zip(["true", ranges.as_str(), allow])
        .map(|(name, value)| {
            format!("      - op: add\n        path: /spec/template/spec/containers/0/env/-\n        value:\n          name: {name}\n          value: \"{value}\"\n")
        })
        .collect::<String>();
        std::fs::write(
            dir.join("kustomization.yaml"),
            format!(
                "resources:\n  - ../../{rel}\npatches:\n  - target:\n      kind: Deployment\n      name: coordinator\n    patch: |-\n{patch}"
            ),
        )?;
        let rendered = render_overlay(&format!("e2e/target/{id}"));
        let _ = std::fs::remove_file(dir.join("kustomization.yaml"));
        let _ = std::fs::remove_dir(&dir);
        let rendered = rendered?;
        ensure!(
            rendered.contains("KUBECLAW_TASK_NETWORK_POLICY_DENY_CIDRS")
                && rendered.contains("KUBECLAW_TASK_NETWORK_POLICY_ALLOW_CIDRS"),
            "the render lacks the gate patch"
        );
        apply_rendered(&rendered)?;
        wait_coordinator()
    }
}

impl Drop for GateOverlay {
    fn drop(&mut self) {
        let restored = layer_of(self.overlay)
            .and_then(|l| render_overlay(&l))
            .and_then(|y| apply_rendered(&y))
            .and_then(|()| wait_coordinator());
        if let Err(e) = restored {
            // Later tests would run against a coordinator that still has the gate on: fail loudly. A second panic during unwinding aborts,
            // so while a test is already failing the message goes to stderr instead.
            let msg = format!("task_target_scope: RESTORE FAILED, the coordinator still runs with the gate on: {e:#}");
            if std::thread::panicking() {
                eprintln!("{msg}");
            } else {
                panic!("{msg}");
            }
        }
    }
}

fn wait_coordinator() -> Result<()> {
    wait_for_rollout_stable(
        "coordinator",
        "app=coordinator",
        Duration::from_secs(180),
        Duration::from_secs(90),
    )
}

/// The cluster's pod and service ranges as the harness gives the broker (`KUBECLAW_INTERNAL_RANGES` on its Deployment).
fn internal_ranges() -> Result<String> {
    let out = kubectl(&[
        "-n",
        NAMESPACE,
        "get",
        "deployment/broker",
        "-o",
        "jsonpath={.spec.template.spec.containers[0].env[?(@.name==\"KUBECLAW_INTERNAL_RANGES\")].value}",
    ])?;
    let ranges = out.trim().to_string();
    ensure!(
        !ranges.is_empty(),
        "HARNESS_BROKEN: the broker Deployment carries no KUBECLAW_INTERNAL_RANGES"
    );
    Ok(ranges)
}

/// Why the CIDR cases cannot run here, or `None`. They need the host fixture on the fixture subnet and a CNI that enforces `ipBlock`.
/// The CNI detector (a `cilium` DaemonSet in kube-system) is new here: egress_cni.rs has none. A profile that declares no fixtures
/// (`KUBECLAW_E2E_HOST_FIXTURES=0`) or runs another CNI skips, saying so; when the variable is unset and the cluster has Cilium the
/// fixture is expected, and its absence is a hard failure, so the cases cannot stay silently skipped.
fn cidr_skip_reason() -> Result<Option<String>> {
    let fixtures = std::env::var("KUBECLAW_E2E_HOST_FIXTURES").ok();
    if fixtures.as_deref() == Some("0") {
        return Ok(Some(
            "this profile has no host fixtures (range-target-ext)".into(),
        ));
    }
    if kubectl(&[
        "-n",
        "kube-system",
        "get",
        "daemonset",
        "cilium",
        "-o",
        "name",
    ])
    .is_err()
    {
        return Ok(Some(
            "the cluster CNI is not Cilium, so ipBlock egress is not known to be enforced".into(),
        ));
    }
    let up = std::process::Command::new("docker")
        .args(["inspect", "-f", "{{.State.Running}}", "range-target-ext"])
        .output()
        .context("HARNESS_BROKEN: docker inspect range-target-ext (is docker on PATH?)")?;
    ensure!(
        String::from_utf8_lossy(&up.stdout).trim() == "true",
        "HARNESS_BROKEN: Cilium cluster, host fixtures not disabled (KUBECLAW_E2E_HOST_FIXTURES={fixtures:?}), but range-target-ext is not running"
    );
    Ok(None)
}

struct World {
    adapter: ChannelHttpProcess,
    admin: AdminSession,
    _credential: TempFile,
    _coord_pf: PortForward,
    _cleanup: Cleanup,
    _gate: Option<GateOverlay>,
    _serial: std::sync::MutexGuard<'static, ()>,
}

impl World {
    fn new() -> Result<World> {
        World::build(None)
    }

    /// A world whose coordinator runs with the per-task network policy gate on.
    fn new_gated() -> Result<World> {
        World::new_gated_with(&format!("{FIXTURE_IP}/32"))
    }

    /// The same with `allow` as the operator's allow-list of `cidr` targets (empty: none accepted).
    fn new_gated_with(allow: &str) -> Result<World> {
        World::build(Some(allow))
    }

    fn build(gated: Option<&str>) -> Result<World> {
        let serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
        let _ring = shared_ring();
        let gate = gated.map(GateOverlay::apply).transpose()?;
        ensure_control_plane()?;
        Cleanup::sweep();
        let cleanup = Cleanup;
        let admin = admin_session(ADMIN, ADMIN_PW)?;
        background_tasks_configured(&admin)?;
        let tools = format!("{IN_SCOPE_TOOL}:{IMAGE}:echo-credentialed");
        let other = format!("{OTHER_TOOL}:{IMAGE}:scope-other");
        let rules = format!("{RULES_TOOL}:{IMAGE}:echo-rules");
        let profile_tool = format!("{PROFILE_TOOL}:{IMAGE}:echo-passthrough");
        let uses = format!(
            "echo:{}",
            json!({"tasks": true, "agents": [
                {"profile": PROFILE, "tools": [IN_SCOPE_TOOL, OTHER_TOOL, PROFILE_TOOL, "echo__*"]},
                {"profile": STAR_PROFILE, "tools": ["echo__*"]},
                {"profile": EXACT_PROFILE, "tools": ["echo__*"]},
            ]})
        );
        let credential = seed_e2e_fixture_with_capability_and(
            CHANNEL,
            USER,
            &[
                "capability:echo",
                "tool:kubeclaw/run_agent",
                "agent:general",
                &format!("agent:{STAR_PROFILE}"),
                &format!("agent:{EXACT_PROFILE}"),
                &format!("tool:{IN_SCOPE_TOOL}"),
                &format!("tool:{OTHER_TOOL}"),
                &format!("tool:{RULES_TOOL}"),
                &format!("tool:{PROFILE_TOOL}"),
            ],
            &[("echo", ECHO_ENDPOINT, &[])],
            &[
                "--capability-uses",
                &uses,
                "--register-tool",
                &tools,
                "--grant-tool",
                IN_SCOPE_TOOL,
                "--register-tool",
                &other,
                "--grant-tool",
                OTHER_TOOL,
                "--register-tool",
                &rules,
                "--grant-tool",
                RULES_TOOL,
                "--register-tool",
                &profile_tool,
                "--grant-tool",
                PROFILE_TOOL,
            ],
        )?;
        let credential_file = write_temp_credential("tts", &credential);
        let credential_guard = TempFile(credential_file.clone());
        let coord_pf = PortForward::start("coordinator", 9000)?;
        let adapter = ChannelHttpProcess::start(
            &channel_http_binary()?,
            &format!("http://127.0.0.1:{}", coord_pf.local_port),
            CHANNEL,
            &credential_file,
        )?;
        // The echo pod reads its own service token from this Secret (an optional env source, read at start): create it, restart the pod.
        let svc_echo = mint_service_token(&admin, "echo")?;
        kubectl_apply(&format!(
            "apiVersion: v1\nkind: Secret\nmetadata:\n  name: {TOKEN_SECRET}\ntype: Opaque\nstringData:\n  token: \"{svc_echo}\"\n"
        ))?;
        kubectl(&[
            "-n",
            NAMESPACE,
            "rollout",
            "restart",
            "deployment/capability-echo",
        ])?;
        ensure!(
            wait_for_deployment("capability-echo", Duration::from_secs(180))
                == RolloutOutcome::Ready,
            "HARNESS_BROKEN: deployment/capability-echo did not become Ready after the restart"
        );
        Ok(World {
            adapter,
            admin,
            _credential: credential_guard,
            _coord_pf: coord_pf,
            _cleanup: cleanup,
            _gate: gate,
            _serial: serial,
        })
    }

    /// Opens the admin session, the port-forward and the adapter again. A coordinator roll (the allow-list changing under a running world)
    /// replaces the pod behind all three, and an adapter never re-attaches by itself.
    fn reconnect(&mut self) -> Result<()> {
        self.admin = admin_session(ADMIN, ADMIN_PW)?;
        self._coord_pf = PortForward::start("coordinator", 9000)?;
        self.adapter = ChannelHttpProcess::start(
            &channel_http_binary()?,
            &format!("http://127.0.0.1:{}", self._coord_pf.local_port),
            CHANNEL,
            &self._credential.0,
        )?;
        Ok(())
    }

    /// One model turn calling `echo__slow_task`: the capability task `ext` exists afterwards, running, in a conversation of the user.
    fn start_parent(&self, ext: &str) -> Result<String> {
        let reply = self.adapter.say(
            NATIVE_USER,
            &unique("tts-conv"),
            &format!(
                "CALL_TOOL:echo__slow_task:{}",
                json!({"external_id": ext, "deadline_seconds": 3600, "description": "target scope parent"})
            ),
            &unique("tts-key"),
        )?;
        ensure!(
            reply.contains("started:"),
            "PRECONDITION: the parent task was not registered (reply: {reply}); rebuild the images and re-apply with `cd e2e && ./cluster-up.sh`"
        );
        let id = psql_scalar(&format!(
            "SELECT id FROM task WHERE capability = 'echo' AND external_id = '{ext}'"
        ))?;
        ensure!(!id.is_empty(), "no task row for external_id {ext}");
        Ok(id)
    }

    /// One model turn calling `echo__start_scoped_run`; the answer is the gateway's `<status> <body>`.
    fn start_run(
        &self,
        ext: &str,
        script: &str,
        scope: Option<&Value>,
        key: &str,
    ) -> Result<(u16, Value)> {
        self.start_run_as(PROFILE, ext, script, scope, key)
    }

    /// `start_run` under the agent profile `profile`.
    fn start_run_as(
        &self,
        profile: &str,
        ext: &str,
        script: &str,
        scope: Option<&Value>,
        key: &str,
    ) -> Result<(u16, Value)> {
        let mut args = json!({
            "external_id": ext,
            "profile": profile,
            "task": script,
            "idempotency_key": key,
        });
        if let Some(scope) = scope {
            args["target_scope"] = scope.clone();
        }
        let reply = self.adapter.say(
            NATIVE_USER,
            &unique("tts-conv"),
            &format!("CALL_TOOL:echo__start_scoped_run:{args}"),
            &unique("tts-key"),
        )?;
        parse_start_answer(&reply)
    }
}

/// The `<status> <json body>` the echo tool returns, found in the reply as three digits that start a word and are followed by ` {`.
fn parse_start_answer(reply: &str) -> Result<(u16, Value)> {
    let bytes = reply.as_bytes();
    for at in 0..bytes.len().saturating_sub(5) {
        let word_start = at == 0 || !bytes[at - 1].is_ascii_alphanumeric();
        if word_start
            && bytes[at..at + 3].iter().all(u8::is_ascii_digit)
            && &bytes[at + 3..at + 5] == b" {"
        {
            let status: u16 = reply[at..at + 3].parse()?;
            let mut stream =
                serde_json::Deserializer::from_str(&reply[at + 4..]).into_iter::<Value>();
            let body = stream.next().and_then(Result::ok).unwrap_or(Value::Null);
            return Ok((status, body));
        }
    }
    anyhow::bail!("no `<status> {{body}}` in the start answer: {reply}")
}

/// The stored tool-result texts of a conversation of this suite's channel.
fn conversation_tool_results(conv: &str) -> Result<Vec<String>> {
    let out = psql_scalar(&format!(
        "SELECT coalesce(string_agg(m.content::text, E'\\n' ORDER BY m.id), '') FROM message m JOIN conversation c ON c.id = m.conversation_id \
         WHERE c.channel_instance_id = '{CHANNEL}' AND c.conversation_ref = '{conv}' AND m.role = 'tool'"
    ))?;
    let mut texts = Vec::new();
    for line in out.lines().filter(|l| !l.trim().is_empty()) {
        let blocks: Value =
            serde_json::from_str(line).context("tool message content is not JSON")?;
        for b in blocks.as_array().cloned().unwrap_or_default() {
            if b["type"] != "tool_result" {
                continue;
            }
            texts.push(match &b["content"] {
                Value::String(t) => t.clone(),
                Value::Array(parts) => parts
                    .iter()
                    .filter_map(|p| p["text"].as_str())
                    .collect::<Vec<_>>()
                    .join(""),
                other => other.to_string(),
            });
        }
    }
    Ok(texts)
}

/// Polls until `agent_run` `id` is terminal (not pending, running or waiting).
fn wait_run_terminal(id: &str) -> Result<String> {
    wait_until(
        &format!("the run {id} to end"),
        BUDGET,
        Duration::from_millis(500),
        || {
            let status = psql_scalar(&format!("SELECT status FROM agent_run WHERE id = '{id}'"))?;
            Ok(
                (!["", "pending", "running", "waiting"].contains(&status.as_str()))
                    .then_some(status),
            )
        },
        || {
            format!(
                "status: {:?}",
                psql_scalar(&format!("SELECT status FROM agent_run WHERE id = '{id}'"))
            )
        },
    )
}

/// The egress events of `reason` attributed to the run `run_id`.
fn run_events(admin: &AdminSession, run_id: &str, reason: &str) -> Result<Vec<Value>> {
    let body: Value = reqwest::blocking::Client::new()
        .get(format!(
            "{}/admin/egress-events?reason={reason}",
            admin.addr
        ))
        .bearer_auth(&admin.token)
        .timeout(Duration::from_secs(20))
        .send()
        .context("GET /admin/egress-events")?
        .error_for_status()?
        .json()?;
    Ok(body["items"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|row| row["agent_run_id"] == run_id)
        .collect())
}

/// A run script of one tool call (the model's final answer echoes that call's result).
fn one_call_script(tool: &str, path: &str) -> String {
    format!(
        "CALL_TOOLS:{}",
        json!([{"name": tool, "input": {"path": path}}])
    )
}

/// The run's result text once it is stored. fake-llm answers `tool result received: <first tool result>`, so a one-call script puts that
/// call's stored result, refusal note included, in the preview. The transcript (`agent_run_message`) is deleted when the run ends.
fn run_result(run_id: &str) -> Result<String> {
    // A capability-started run is a child task: its result is never delivered to a parent turn, so the run row keeps an empty preview and
    // the report lives in the task row of the same id.
    let query = format!(
        "SELECT COALESCE(NULLIF(r.result_preview, ''), t.result_preview, '') FROM agent_run r LEFT JOIN task t ON t.id = r.id WHERE r.id = '{run_id}'"
    );
    wait_until(
        &format!("the result text of run {run_id}"),
        BUDGET,
        Duration::from_millis(500),
        || {
            let text = psql_scalar(&query)?;
            Ok((!text.trim().is_empty()).then_some(text))
        },
        || format!("{:?}", psql_scalar(&query)),
    )
}

/// Every egress event (any reason) of `tool` attributed to the run.
fn run_events_of_tool(admin: &AdminSession, run_id: &str, tool: &str) -> Result<Vec<Value>> {
    let body: Value = reqwest::blocking::Client::new()
        .get(format!("{}/admin/egress-events?tool={tool}", admin.addr))
        .bearer_auth(&admin.token)
        .timeout(Duration::from_secs(20))
        .send()
        .context("GET /admin/egress-events")?
        .error_for_status()?
        .json()?;
    Ok(body["items"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|row| row["agent_run_id"] == run_id)
        .collect())
}

/// A run of `one_call_script(IN_SCOPE_TOOL, ..)`: it completed, its call was answered with the upstream's body, and no egress event of any
/// reason is attributed to the call.
fn check_in_scope_run(w: &World, run_id: &str) -> Result<()> {
    let status = wait_run_terminal(run_id)?;
    ensure!(
        status == "completed",
        "run {run_id} ended {status}, not completed"
    );
    let result = run_result(run_id)?;
    ensure!(
        result.contains("\"headers\""),
        "the in-scope call was not answered by the upstream: {result}"
    );
    ensure!(
        !result.contains("refused"),
        "the in-scope result carries a refusal: {result}"
    );
    let events = run_events_of_tool(&w.admin, run_id, IN_SCOPE_TOOL)?;
    ensure!(
        events.is_empty(),
        "the in-scope call produced egress events: {events:?}"
    );
    Ok(())
}

/// A run of `one_call_script(OTHER_TOOL, ..)`: it completed, the broker refused the call out of scope (one event, listed for the run), and the
/// run's result carries the fixed out-of-scope note.
fn check_out_of_scope_run(w: &World, run_id: &str) -> Result<()> {
    let status = wait_run_terminal(run_id)?;
    ensure!(
        status == "completed",
        "run {run_id} ended {status}, not completed"
    );
    let events = wait_until(
        "the out_of_scope egress event of the run",
        BUDGET,
        Duration::from_millis(500),
        || {
            let rows = run_events(&w.admin, run_id, "out_of_scope")?;
            Ok((!rows.is_empty()).then_some(rows))
        },
        || format!("{:?}", run_events(&w.admin, run_id, "out_of_scope")),
    )?;
    ensure!(
        events.len() == 1,
        "exactly one out_of_scope row: {events:?}"
    );
    ensure!(
        events[0]["tool"] == OTHER_TOOL,
        "the refused tool: {}",
        events[0]
    );
    ensure!(
        events[0]["entry"] == "scope-other",
        "the refused entry: {}",
        events[0]
    );
    let result = run_result(run_id)?;
    ensure!(
        result.contains(OUT_OF_SCOPE_NOTE),
        "the run's result lacks the out-of-scope note: {result}"
    );
    ensure!(
        !result.contains("\"headers\""),
        "the refused call carries an upstream body: {result}"
    );
    Ok(())
}

#[test]
fn scoped_run_in_scope_ok_and_out_of_scope_refused() -> Result<()> {
    let w = World::new()?;
    let ext = unique(&format!("{EXT_PREFIX}scoped"));
    let parent = w.start_parent(&ext)?;
    let scope = json!({"targets": [{"host": UPSTREAM_HOST, "ports": [8080]}]});

    // The first start sets the scope: 202, the run view echoes the canonical scope and the root.
    let (status, view) = w.start_run(
        &ext,
        &one_call_script(IN_SCOPE_TOOL, "/get"),
        Some(&scope),
        &format!("{ext}:0"),
    )?;
    ensure!(status == 202, "the scoped start: {status} {view}");
    let run_id = view["id"].as_str().context("no run id")?.to_string();
    ensure!(
        view["target_scope"]["task_id"] == parent.as_str(),
        "the scope root is the parent task: {view}"
    );
    ensure!(
        view["target_scope"]["targets"][0]["host"] == UPSTREAM_HOST,
        "the canonical scope is echoed: {view}"
    );
    ensure!(
        psql_scalar(&format!(
            "SELECT target_scope_root::text FROM task WHERE id = '{parent}'"
        ))? == parent,
        "the scope is stored on the parent task"
    );

    // The run completed; the in-scope call was answered, the other host's call was refused out of scope.
    check_in_scope_run(&w, &run_id)?;

    // Control without a scope: the same tool of the other host, called from an ordinary turn, is answered, so the refusal above comes from
    // the scope and not from the entry.
    let conv = unique("tts-conv");
    let reply = w.adapter.say(
        NATIVE_USER,
        &conv,
        &format!("CALL_TOOL:{OTHER_TOOL}:{}", json!({"path": "/"})),
        &unique("tts-key"),
    )?;
    let turn = psql_scalar(&format!(
        "SELECT id FROM turn WHERE channel_instance_id = '{CHANNEL}' AND conversation_ref = '{conv}' ORDER BY created_at DESC LIMIT 1"
    ))?;
    let control = conversation_tool_results(&conv)?.join("\n");
    ensure!(
        !control.contains("outbound connections were refused")
            && !reply.contains("outbound connections were refused"),
        "the unscoped control was refused: {control} / {reply}"
    );
    let control_events: Vec<Value> = reqwest::blocking::Client::new()
        .get(format!(
            "{}/admin/egress-events?turn={}",
            w.admin.addr,
            turn.trim()
        ))
        .bearer_auth(&w.admin.token)
        .timeout(Duration::from_secs(20))
        .send()?
        .error_for_status()?
        .json::<Value>()?["items"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    ensure!(
        control_events.is_empty(),
        "the unscoped control produced egress events: {control_events:?}"
    );

    // A second run of the same task without a scope inherits it (and is refused out of scope the same way).
    let (status, second) = w.start_run(
        &ext,
        &one_call_script(OTHER_TOOL, "/"),
        None,
        &format!("{ext}:1"),
    )?;
    ensure!(status == 202, "the second start: {status} {second}");
    ensure!(
        second["target_scope"] == view["target_scope"],
        "the second run inherits the scope: {second}"
    );
    let second_id = second["id"].as_str().context("no run id")?.to_string();
    check_out_of_scope_run(&w, &second_id)?;

    // A different scope on the same task is refused and writes nothing.
    let other = json!({"targets": [{"host": "other.example.test"}]});
    let (status, refused) = w.start_run(
        &ext,
        &one_call_script(IN_SCOPE_TOOL, "/get"),
        Some(&other),
        &format!("{ext}:2"),
    )?;
    ensure!(status == 409, "a different scope: {status} {refused}");
    ensure!(
        psql_scalar(&format!(
            "SELECT count(*) FROM task WHERE parent_task_id = '{parent}'"
        ))? == "2",
        "a refused start created a task"
    );
    Ok(())
}

/// The broker's audit lines for `reason=path_not_allowed`, newest last.
fn path_audit_lines() -> Result<Vec<String>> {
    Ok(strip_ansi_codes(&deployment_logs("broker")?)
        .lines()
        .filter(|l| l.contains("kubeclaw-broker: audit") && l.contains("reason=path_not_allowed"))
        .map(str::to_string)
        .collect())
}

#[test]
fn catalog_path_rules_refuse_with_path_not_allowed() -> Result<()> {
    let w = World::new()?;
    let call = |path: &str| -> Result<(String, String, String)> {
        let conv = unique("tts-conv");
        let reply = w.adapter.say(
            NATIVE_USER,
            &conv,
            &format!("CALL_TOOL:{RULES_TOOL}:{}", json!({ "path": path })),
            &unique("tts-key"),
        )?;
        let turn = psql_scalar(&format!(
            "SELECT id FROM turn WHERE channel_instance_id = '{CHANNEL}' AND conversation_ref = '{conv}' ORDER BY created_at DESC LIMIT 1"
        ))?;
        Ok((turn.trim().to_string(), reply, conv))
    };
    let events = |turn: &str| -> Result<Vec<Value>> {
        let body: Value = reqwest::blocking::Client::new()
            .get(format!("{}/admin/egress-events?turn={turn}", w.admin.addr))
            .bearer_auth(&w.admin.token)
            .timeout(Duration::from_secs(20))
            .send()
            .context("GET /admin/egress-events")?
            .error_for_status()?
            .json()?;
        Ok(body["items"].as_array().cloned().unwrap_or_default())
    };

    // Control: the allowed method and path is answered and leaves no event.
    let (control_turn, reply, control_conv) = call("/get")?;
    ensure!(
        reply.contains("\"headers\"")
            || conversation_tool_results(&control_conv)?
                .iter()
                .any(|t| t.contains("\"headers\"")),
        "the allowed request was not answered: {reply}"
    );
    ensure!(
        events(&control_turn)?.is_empty(),
        "an allowed request produced events"
    );

    // A path the allow list has no GET rule for (a denied method), and an encoded slash.
    for (path, rule_prefix) in [("/post", "allow-miss"), ("/get%2Fx", "hygiene:")] {
        // The count and the wait use one predicate: the lines of THIS rule (an earlier path left a line of the other rule behind).
        let this_rule = |l: &str| {
            l.contains("kubeclaw-broker: audit")
                && l.contains("reason=path_not_allowed")
                && l.contains("layer=catalog")
                && l.contains(&format!("rule={rule_prefix}"))
        };
        let before = count_matching_log_lines("broker", this_rule)?;
        let (turn, reply, conv) = call(path)?;
        ensure!(
            !reply.contains("\"headers\""),
            "{path} was answered although the entry's rules refuse it: {reply}"
        );
        // The refusal marker: the stored result of the refused call carries the fixed note for a path-rule refusal.
        let stored = wait_until(
            &format!("the refusal note in the stored result for {path}"),
            Duration::from_secs(30),
            Duration::from_millis(500),
            || {
                let texts = conversation_tool_results(&conv)?;
                Ok(texts.iter().any(|t| t.contains(PATH_NOTE)).then_some(texts))
            },
            || format!("{:?}", conversation_tool_results(&conv)),
        )?;
        ensure!(
            stored.iter().all(|t| !t.contains("\"headers\"")),
            "{path}: a stored result carries the upstream body: {stored:?}"
        );
        let rows = wait_until(
            &format!("the path_not_allowed event for {path}"),
            Duration::from_secs(30),
            Duration::from_millis(500),
            || {
                let rows = events(&turn)?;
                Ok((!rows.is_empty()).then_some(rows))
            },
            || format!("{:?}", events(&turn)),
        )?;
        ensure!(rows.len() == 1, "one row for {path}: {rows:?}");
        ensure!(
            rows[0]["reason"] == "path_not_allowed",
            "reason: {}",
            rows[0]
        );
        ensure!(rows[0]["entry"] == "echo-rules", "entry: {}", rows[0]);
        ensure!(rows[0]["tool"] == RULES_TOOL, "tool: {}", rows[0]);
        // The audit line names the layer and the rule, never the path.
        wait_for_a_new_matching_log_line("broker", before, this_rule, Duration::from_secs(20))?;
        let lines = path_audit_lines()?;
        ensure!(
            lines
                .iter()
                .all(|l| !l.contains("%2F") && !l.contains("/post") && !l.contains("/get/")),
            "an audit line carries a path: {lines:?}"
        );
    }
    Ok(())
}

/// The scope of the gate cases: the echo upstream by host (the broker baseline) and the fixture's address by `cidr` (the direct path).
fn cidr_scope() -> Value {
    json!({"targets": [
        {"host": UPSTREAM_HOST, "ports": [8080]},
        {"cidr": format!("{FIXTURE_IP}/32"), "ports": [FIXTURE_PORT]},
    ]})
}

/// A run script of one profile-tool call to `url` (a direct request: the tool pod connects itself).
fn direct_call_script(url: &str) -> String {
    format!(
        "CALL_TOOLS:{}",
        json!([{"name": PROFILE_TOOL, "input": {"url": url}}])
    )
}

/// Starts a run of `script` on the task `ext` and waits for it to end; returns its id and its result text.
fn run_to_result(
    w: &World,
    ext: &str,
    script: &str,
    scope: Option<&Value>,
    n: u32,
) -> Result<(String, String)> {
    let (status, view) = w.start_run(ext, script, scope, &format!("{ext}:{n}"))?;
    ensure!(status == 202, "start {n}: {status} {view}");
    let id = view["id"].as_str().context("no run id")?.to_string();
    let end = wait_run_terminal(&id)?;
    ensure!(end == "completed", "run {id} ended {end}, not completed");
    let result = run_result(&id)?;
    Ok((id, result))
}

/// The per-task policy of the root, or `None`.
fn task_policy(root: &str) -> Result<Option<String>> {
    let out = kubectl(&[
        "-n",
        NAMESPACE,
        "get",
        "networkpolicy",
        &format!("kc-task-{root}"),
        "--ignore-not-found",
        "-o",
        "name",
    ])?;
    Ok((!out.trim().is_empty()).then(|| out.trim().to_string()))
}

#[test]
fn raw_connect_from_a_scoped_profile_pod_stays_in_scope() -> Result<()> {
    if let Some(why) = cidr_skip_reason()? {
        eprintln!("SKIPPED raw_connect_from_a_scoped_profile_pod_stays_in_scope: {why}");
        return Ok(());
    }
    let w = World::new_gated()?;
    let ext = unique(&format!("{EXT_PREFIX}cidr"));
    let parent = w.start_parent(&ext)?;
    let scope = cidr_scope();

    // A direct request inside the cidr: the scoped pod's only way out is the per-task policy, and it is answered.
    let (_, inside) = run_to_result(
        &w,
        &ext,
        &direct_call_script(&format!("http://{FIXTURE_IP}:{FIXTURE_PORT}/get")),
        Some(&scope),
        0,
    )?;
    ensure!(
        inside.contains("\"headers\""),
        "the direct request inside the cidr was not answered: {inside}"
    );
    ensure!(
        task_policy(&parent)?.is_some(),
        "no per-task policy exists for the root while its pod ran"
    );

    // Positive control: the same tool, unscoped (an ordinary turn), is a profile-labelled pod, and the operator's e2e-scoped-egress policy
    // opens the neighbour to it. So the refusal below comes from the per-task policy, not from the neighbour or the tool.
    let conv = unique("tts-conv");
    let reply = w.adapter.say(
        NATIVE_USER,
        &conv,
        &format!("CALL_TOOL:{PROFILE_TOOL}:{}", json!({"url": NEIGHBOUR_URL})),
        &unique("tts-key"),
    )?;
    let stored = conversation_tool_results(&conv)?.join("\n");
    ensure!(
        reply.contains("\"headers\"") || stored.contains("\"headers\""),
        "the unscoped profile call did not reach the neighbour (the control is broken): {reply} / {stored}"
    );

    // A direct request outside the cidr, from the scoped pod, never connects: the pod carries the task-scope label and not the profile
    // label, so the operator policy above does not apply. The failure must be the transport's (a dropped SYN times out, a reset is a
    // connect error or a refusal), the way egress_profiles.rs asserts it; any other failure would also lack the body.
    let (_, outside) = run_to_result(&w, &ext, &direct_call_script(NEIGHBOUR_URL), None, 1)?;
    ensure!(
        !outside.contains("\"headers\""),
        "the scoped pod reached the neighbour outside its cidr: {outside}"
    );
    ensure!(
        outside.contains("request failed"),
        "the call did not fail in the tool's request: {outside}"
    );
    ensure!(
        outside.contains("timed out")
            || outside.contains("client error (Connect)")
            || outside.contains("refused"),
        "expected a connect timeout or refusal, got: {outside}"
    );
    ensure!(
        !outside.contains("dns error"),
        "the neighbour is an IP; a resolver error is the wrong failure: {outside}"
    );

    // The scoped, task-scope-labelled profile pod still reaches the broker (a path call, in scope): the per-task policy narrows the pod's
    // direct connections only, never the base rule that lets a workload talk to the broker.
    let (_, via_broker) = run_to_result(&w, &ext, &one_call_script(PROFILE_TOOL, "/get"), None, 3)?;
    ensure!(
        via_broker.contains("\"headers\"") && !via_broker.contains("refused"),
        "the scoped profile pod did not reach the broker: {via_broker}"
    );

    // The broker baseline still works in the same scoped task.
    let (baseline, _) = run_to_result(&w, &ext, &one_call_script(IN_SCOPE_TOOL, "/get"), None, 2)?;
    check_in_scope_run(&w, &baseline)?;
    Ok(())
}

#[test]
fn policy_removed_after_the_task_ends() -> Result<()> {
    let w = World::new_gated()?;
    let ext = unique(&format!("{EXT_PREFIX}sweep"));
    let parent = w.start_parent(&ext)?;
    ensure!(
        task_policy(&parent)?.is_none(),
        "a policy exists before any scoped call"
    );

    // The first scoped profile call makes the coordinator write the policy; whether the request itself is answered does not matter here.
    run_to_result(
        &w,
        &ext,
        &direct_call_script(&format!("http://{FIXTURE_IP}:{FIXTURE_PORT}/get")),
        Some(&cidr_scope()),
        0,
    )?;
    ensure!(
        task_policy(&parent)?.is_some(),
        "the per-task policy is missing while the root task runs"
    );

    // Cancel the root: the next sweep (every 30 s) deletes the policy.
    w.admin.json(&["task", "cancel", &parent])?;
    wait_until(
        &format!("the policy kc-task-{parent} to be removed"),
        SWEEP_WAIT,
        Duration::from_secs(2),
        || Ok(task_policy(&parent)?.is_none().then_some(())),
        || format!("{:?}", task_policy(&parent)),
    )?;
    Ok(())
}

/// A documentation range the allow-list cases list, and one they start outside it. Neither is ever dialled.
const LISTED_RANGE: &str = "198.51.100.0/24";
const UNLISTED_RANGE: &str = "203.0.113.0/24";

/// The 400 text of a `cidr` target outside the operator's allow-list.
fn not_allowed_text(cidr: &str) -> String {
    format!("cidr target {cidr} is not inside a range the operator allows for task scopes")
}

/// A scope holding only the `cidr` target `cidr` (no host: nothing is dialled, so no fixture is needed).
fn documentation_scope(cidr: &str) -> Value {
    json!({"targets": [{"cidr": cidr, "ports": [443]}]})
}

/// The number of per-task policies of any root.
fn scope_policies() -> Result<usize> {
    let out = kubectl(&[
        "-n",
        NAMESPACE,
        "get",
        "networkpolicy",
        "-l",
        "kubeclaw.io/task-scope",
        "-o",
        "name",
    ])?;
    Ok(out.lines().filter(|l| !l.trim().is_empty()).count())
}

/// With the gate on, a start whose scope holds a `cidr` target outside the allow-list answers 400 `target_scope_invalid`, stores nothing and
/// leaves no policy; the control with the listed range is accepted (and its parent is cancelled at the end).
fn check_refused_outside_the_list(w: &World, tag: &str, accepts_listed: bool) -> Result<()> {
    let ext = unique(&format!("{EXT_PREFIX}{tag}"));
    let parent = w.start_parent(&ext)?;
    let (status, body) = w.start_run(
        &ext,
        &one_call_script(IN_SCOPE_TOOL, "/get"),
        Some(&documentation_scope(UNLISTED_RANGE)),
        &format!("{ext}:0"),
    )?;
    ensure!(status == 400, "the start outside the list: {status} {body}");
    let text = body.to_string();
    ensure!(
        text.contains("target_scope_invalid"),
        "the refusal code: {text}"
    );
    ensure!(
        text.contains(&not_allowed_text(UNLISTED_RANGE)),
        "the refusal text: {text}"
    );
    ensure!(
        psql_scalar(&format!(
            "SELECT count(*) FROM task WHERE parent_task_id = '{parent}'"
        ))? == "0",
        "a refused start created a run"
    );
    ensure!(
        psql_scalar(&format!(
            "SELECT count(*) FROM task WHERE id = '{parent}' AND target_scope_root IS NOT NULL"
        ))? == "0",
        "a refused start stored a scope on the parent"
    );
    ensure!(
        scope_policies()? == 0,
        "a per-task policy exists after a refused start"
    );

    // The listed range: accepted with the allow-list, refused with an empty one.
    let (status, body) = w.start_run(
        &ext,
        &one_call_script(IN_SCOPE_TOOL, "/get"),
        Some(&documentation_scope(LISTED_RANGE)),
        &format!("{ext}:1"),
    )?;
    if accepts_listed {
        ensure!(status == 202, "the start inside the list: {status} {body}");
        w.admin.json(&["task", "cancel", &parent])?;
    } else {
        ensure!(
            status == 400 && body.to_string().contains(&not_allowed_text(LISTED_RANGE)),
            "an empty list accepted or mis-refused a cidr target: {status} {body}"
        );
    }
    Ok(())
}

#[test]
fn a_cidr_scope_outside_the_allow_list_is_refused_and_leaves_no_policy() -> Result<()> {
    {
        let w = World::new_gated_with(LISTED_RANGE)?;
        check_refused_outside_the_list(&w, "allow", true)?;
    }
    // An empty list accepts no `cidr` target at all (the gate's default).
    let w = World::new_gated_with("")?;
    check_refused_outside_the_list(&w, "empty", false)
}

#[test]
fn narrowing_the_allow_list_removes_the_policy_of_a_running_engagement() -> Result<()> {
    if let Some(why) = cidr_skip_reason()? {
        eprintln!(
            "SKIPPED narrowing_the_allow_list_removes_the_policy_of_a_running_engagement: {why}"
        );
        return Ok(());
    }
    let mut w = World::new_gated()?;
    let ext = unique(&format!("{EXT_PREFIX}narrow"));
    let parent = w.start_parent(&ext)?;
    run_to_result(
        &w,
        &ext,
        &direct_call_script(&format!("http://{FIXTURE_IP}:{FIXTURE_PORT}/get")),
        Some(&cidr_scope()),
        0,
    )?;
    ensure!(
        task_policy(&parent)?.is_some(),
        "the per-task policy is missing while the root task runs"
    );

    // The operator narrows the list to a range that no longer covers the target; the parent keeps running.
    w._gate
        .as_ref()
        .context("a gated world holds its overlay")?
        .reapply(LISTED_RANGE)?;
    wait_until(
        &format!("the policy kc-task-{parent} to be removed after the list narrowed"),
        SWEEP_WAIT,
        Duration::from_secs(2),
        || Ok(task_policy(&parent)?.is_none().then_some(())),
        || format!("{:?}", task_policy(&parent)),
    )?;
    ensure!(
        psql_scalar(&format!("SELECT status FROM task WHERE id = '{parent}'"))? == "running",
        "the task must still be running: the sweep removes the policy, not the task"
    );

    // The roll replaced the coordinator pod: the port-forwards and the adapter of this world point at the old one.
    w.reconnect()?;

    // A further call of the same task is refused with the fixed text and never connects.
    let (_, refused) = run_to_result(
        &w,
        &ext,
        &direct_call_script(&format!("http://{FIXTURE_IP}:{FIXTURE_PORT}/get")),
        None,
        1,
    )?;
    ensure!(
        refused.contains(
            "The task's target scope no longer fits the operator's network rules; the tool was not started."
        ),
        "the further call lacks the refusal text: {refused}"
    );
    ensure!(
        !refused.contains("\"headers\""),
        "the refused call reached the fixture: {refused}"
    );
    Ok(())
}

/// Stores the agent profile `name` selecting `tools`.
fn put_profile(admin: &AdminSession, name: &str, tools: &[&str]) -> Result<()> {
    let body = json!({
        "description": format!("e2e exact-name profile {name}"),
        "system_prompt": "Complete the task you are given, then reply with a concise report.",
        "tools": tools,
        "modes": "both",
    });
    let file = std::env::temp_dir().join(format!("{name}-{}.json", std::process::id()));
    std::fs::write(&file, body.to_string()).context("writing the profile file")?;
    let path = file.to_string_lossy().to_string();
    let out = admin.json(&["agent-profile", "put", name, "--file", &path]);
    let _ = std::fs::remove_file(&file);
    ensure!(out?["name"] == name, "the profile {name} was not stored");
    Ok(())
}

#[test]
fn a_scoped_run_is_offered_only_exact_capability_names() -> Result<()> {
    let w = World::new()?;
    put_profile(&w.admin, STAR_PROFILE, &["*"])?;
    put_profile(&w.admin, EXACT_PROFILE, &[ECHO_TOOL])?;
    let marker = unique("tts-marker");
    let script = format!(
        "CALL_TOOLS:{}",
        json!([{"name": ECHO_TOOL, "input": {"text": marker}}])
    );
    let scope = json!({"targets": [{"host": UPSTREAM_HOST, "ports": [8080]}]});
    // One run of `profile` on a fresh parent, under the scope or without; returns the run's result text.
    let run = |profile: &str, tag: &str, scoped: bool| -> Result<String> {
        let ext = unique(&format!("{EXT_PREFIX}{tag}"));
        w.start_parent(&ext)?;
        let (status, view) = w.start_run_as(
            profile,
            &ext,
            &script,
            scoped.then_some(&scope),
            &format!("{ext}:0"),
        )?;
        ensure!(status == 202, "the {tag} start: {status} {view}");
        let id = view["id"].as_str().context("no run id")?.to_string();
        let end = wait_run_terminal(&id)?;
        ensure!(end == "completed", "run {id} ended {end}, not completed");
        run_result(&id)
    };

    // A `*` profile in a scoped run is offered no capability tool: the call is refused as unknown and the capability never answers.
    let star = run(STAR_PROFILE, "star", true)?;
    ensure!(
        star.contains(&format!("unknown tool {ECHO_TOOL}")) && !star.contains("verified principal"),
        "a scoped run under `*` was offered a capability tool: {star}"
    );
    // The profile that names the tool exactly is offered it in the same scoped run.
    let exact = run(EXACT_PROFILE, "exact", true)?;
    ensure!(
        exact.contains(&marker) && exact.contains("verified principal"),
        "a scoped run naming the tool was not answered: {exact}"
    );
    // Positive control: the `*` profile without a scope is offered the tool as before.
    let unscoped = run(STAR_PROFILE, "unscoped", false)?;
    ensure!(
        unscoped.contains(&marker) && unscoped.contains("verified principal"),
        "an unscoped run under `*` lost the capability tool: {unscoped}"
    );
    Ok(())
}

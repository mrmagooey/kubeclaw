// e2e/tests/egress_cni.rs
//
// E3 (egress visibility): the OPTIONAL Cilium flow reader (`deploy/components/hubble-egress`). A REAL coordinator-dispatched
// tool Job (the reference `tool-http-get`, registered UNPROFILED, as in tool_direct_egress.rs) connects DIRECTLY to the
// coordinator's gateway port (ClusterIP:9003). The NetworkPolicy drops the SYN; the reader (a DaemonSet in its own namespace,
// reading the node's Hubble socket) posts the drop to the coordinator as `source: cni`, reason `network_policy`; the event is
// listed at `GET /admin/egress-events` with the call's turn and job, and the failed call is tagged `egress_denied` (E2) in the
// activity view and in the persisted transcript. A call through the broker (admitted) is not tagged.
//
// The component is NOT part of the e2e overlay. The test renders a temporary layer ABOVE the active profile's overlay
// (`support::profile_overlay_dir`: `e2e/manifests`, or `e2e/manifests-ha` on the HA profile; both sit at or above the layer that sets
// `namespace:`) that lists the component last, applies it as a cluster admin, and on Drop re-applies that same overlay (the
// coordinator env and NetworkPolicy peer go back), deletes the reader namespace and the Role/RoleBinding the component put in
// the KubeClaw namespace, and waits for the coordinator rollout both ways.
//
// CNI `dest` is the backend POD ip:port (DNAT precedes policy), so the test expects one of the coordinator pod IPs.
// Reaches no host fixture, so it runs on the fixture-less profile too. Run with `-- --test-threads=1`.
mod support;

use std::io::Write;
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use support::*;

const CHANNEL: &str = "egress-cni-http";
const USER: &str = "egress-cni-user";
const NATIVE_USER: &str = "e2e-user";
const ADMIN: &str = "egress-cni-admin";
const ADMIN_PW: &str = "egress-cni-admin-password-1";
const IMAGE: &str = "tool-http-get:e2e";
const TOOL: &str = "egress_cni_get";
const READER_NS: &str = "kubeclaw-flow-reader";
const NOTE: &str =
    "[network: outbound connections were refused (destination blocked by network policy)]";
const FIXTURE_SUBNET_PREFIX: &str = "192.168.58";

fn repo_root() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .canonicalize()
        .expect("repo root")
}

/// Renders `rel_dir` (repo-relative) with the harness's pinned kubectl and rewrites the fixture subnet like
/// harness-lib.sh's `harness_render_rewrite`.
fn render(rel_dir: &str) -> Result<String> {
    let out = kubectl_cmd()
        .args(["kustomize", rel_dir])
        .current_dir(repo_root())
        .output()
        .context("spawning kubectl kustomize")?;
    ensure!(
        out.status.success(),
        "kubectl kustomize {rel_dir} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8(out.stdout)?;
    let subnet = std::env::var("KUBECLAW_E2E_SUBNET").unwrap_or_default();
    let prefix = subnet
        .strip_suffix(".0/24")
        .unwrap_or(FIXTURE_SUBNET_PREFIX);
    Ok(if prefix == FIXTURE_SUBNET_PREFIX {
        text
    } else {
        text.replace(&format!("{FIXTURE_SUBNET_PREFIX}."), &format!("{prefix}."))
    })
}

/// `kubectl apply -f -` with the objects' own namespaces (the render spans two namespaces).
fn apply_rendered(yaml: &str) -> Result<()> {
    let mut child = kubectl_cmd()
        .args(["apply", "-f", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("spawning kubectl apply")?;
    child
        .stdin
        .take()
        .expect("stdin was piped")
        .write_all(yaml.as_bytes())?;
    let out = child.wait_with_output()?;
    ensure!(
        out.status.success(),
        "kubectl apply failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

/// The temporary layer: the ACTIVE PROFILE's e2e overlay (`support::profile_overlay_dir`: `e2e/manifests-ha` on the HA profile)
/// plus the component (listed last), the reader image pointed at the e2e build.
fn layer_with_component(overlay: &str) -> Result<String> {
    let id = format!("egress-cni-layer-{}", std::process::id());
    let dir = repo_root().join("e2e/target").join(&id);
    std::fs::create_dir_all(&dir)?;
    let kustomization = layer_kustomization(overlay);
    std::fs::write(dir.join("kustomization.yaml"), kustomization)?;
    let rendered = render(&format!("e2e/target/{id}"));
    let _ = std::fs::remove_file(dir.join("kustomization.yaml"));
    let _ = std::fs::remove_dir(&dir);
    rendered
}

/// The layer's kustomization (it lives in `e2e/target/<id>/`): `overlay` (repo-relative, `e2e/...`) as its one resource.
fn layer_kustomization(overlay: &str) -> String {
    let rel = overlay
        .strip_prefix("e2e/")
        .expect("the profile overlay lives under e2e/");
    format!(
        "resources:\n  - ../../{rel}\ncomponents:\n  - ../../../deploy/components/hubble-egress\nimages:\n  - name: REGISTRY/kubeclaw-flow-reader\n    newName: kubeclaw-flow-reader\n    newTag: e2e\n"
    )
}

fn wait_coordinator() -> Result<()> {
    wait_for_rollout_stable(
        "coordinator",
        "app=coordinator",
        Duration::from_secs(180),
        Duration::from_secs(90),
    )
}

/// Applies the component on top of the profile's overlay (`overlay`, from `support::ensure_overlay_matches_live_mode`); restores
/// the cluster on Drop by re-applying that SAME overlay, never the plain `e2e/manifests` (which would turn the HA profile's three
/// active coordinators into one single-mode replica).
struct ReaderComponent {
    overlay: &'static str,
}

impl ReaderComponent {
    fn apply(&self) -> Result<()> {
        if kubectl(&["get", "namespace", READER_NS, "-o", "name"]).is_ok() {
            eprintln!("egress_cni: namespace {READER_NS} already exists (a crashed run?); applying over it, Drop cleans up");
        }
        let rendered = layer_with_component(self.overlay)?;
        ensure!(
            rendered.contains("KUBECLAW_FLOW_READER_SERVICE_ACCOUNT"),
            "the render lacks the coordinator patch"
        );
        apply_rendered(&rendered)?;
        kubectl(&[
            "-n",
            READER_NS,
            "rollout",
            "status",
            "ds/kubeclaw-flow-reader",
            "--timeout=240s",
        ])
        .context("the flow reader DaemonSet never became ready")?;
        let ds: Value = serde_json::from_str(&kubectl(&[
            "-n",
            READER_NS,
            "get",
            "ds",
            "kubeclaw-flow-reader",
            "-o",
            "json",
        ])?)?;
        let desired = ds["status"]["desiredNumberScheduled"]
            .as_i64()
            .unwrap_or(-1);
        ensure!(
            desired >= 1 && ds["status"]["numberReady"].as_i64() == Some(desired),
            "the DaemonSet is not ready on every node: {}",
            ds["status"]
        );
        wait_coordinator()
    }

    /// Every step runs whatever an earlier one did; all errors are collected.
    fn restore(&self) -> Result<()> {
        let mut errors: Vec<String> = Vec::new();
        let mut step = |what: &str, r: Result<()>| {
            if let Err(e) = r {
                errors.push(format!("{what}: {e:#}"));
            }
        };
        step(
            "delete the reader namespace",
            kubectl(&[
                "delete",
                "namespace",
                READER_NS,
                "--ignore-not-found",
                "--wait=true",
            ])
            .map(drop),
        );
        for kind in ["role", "rolebinding"] {
            step(
                &format!("delete the {kind}"),
                kubectl(&[
                    "-n",
                    NAMESPACE,
                    "delete",
                    kind,
                    "kubeclaw-flow-reader",
                    "--ignore-not-found",
                ])
                .map(drop),
            );
        }
        step(
            "re-apply the profile overlay",
            render(self.overlay).and_then(|y| apply_rendered(&y)),
        );
        step("wait for the coordinator rollout", wait_coordinator());
        ensure!(errors.is_empty(), "{}", errors.join("; "));
        Ok(())
    }
}

impl Drop for ReaderComponent {
    fn drop(&mut self) {
        if let Err(e) = self.restore() {
            eprintln!(
                "egress_cni: RESTORE FAILED, the cluster still carries the flow reader: {e:#}"
            );
        }
    }
}

struct Restore;

impl Restore {
    fn sweep() {
        for sql in [
            format!("DELETE FROM tool_manifest WHERE name = '{TOOL}'"),
            format!("DELETE FROM conversation WHERE channel_instance_id = '{CHANNEL}'"),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("egress_cni cleanup failed ({sql}): {e:#}");
            }
        }
    }
}

impl Drop for Restore {
    fn drop(&mut self) {
        Restore::sweep();
    }
}

struct TempFile(std::path::PathBuf);
impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn turn_of(conv: &str) -> Result<String> {
    let id = psql_scalar(&format!(
        "SELECT id FROM turn WHERE channel_instance_id = '{CHANNEL}' AND conversation_ref = '{conv}' ORDER BY created_at DESC LIMIT 1"
    ))?;
    let id = id.trim().to_string();
    ensure!(!id.is_empty(), "no turn row for conversation {conv}");
    Ok(id)
}

fn events_of(admin: &AdminSession, turn: &str, source: Option<&str>) -> Result<Vec<Value>> {
    let filter = source.map(|s| format!("&source={s}")).unwrap_or_default();
    let body: Value = reqwest::blocking::Client::new()
        .get(format!(
            "{}/admin/egress-events?turn={turn}{filter}",
            admin.addr
        ))
        .bearer_auth(&admin.token)
        .timeout(Duration::from_secs(20))
        .send()
        .context("GET /admin/egress-events")?
        .error_for_status()?
        .json()?;
    Ok(body["items"].as_array().cloned().unwrap_or_default())
}

fn finished_events(admin: &AdminSession, turn: &str) -> Result<Vec<Value>> {
    let resp = reqwest::blocking::Client::new()
        .get(format!("{}/v1/activity/turns/{turn}", admin.addr))
        .bearer_auth(&admin.token)
        .timeout(Duration::from_secs(30))
        .send()
        .context("GET /v1/activity/turns/{turn}")?;
    ensure!(
        resp.status().is_success(),
        "turn view: HTTP {}",
        resp.status()
    );
    let body: Value = resp.json()?;
    Ok(body["events"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter(|e| e["kind"] == "tool.finished")
                .cloned()
                .collect()
        })
        .unwrap_or_default())
}

fn persisted_tool_results(conv: &str) -> Result<Vec<String>> {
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

fn jsonpath(args: &[&str], path: &str) -> Result<String> {
    let mut a: Vec<&str> = args.to_vec();
    let p = format!("jsonpath={path}");
    a.extend(["-o", &p]);
    Ok(kubectl(&a)?.trim().to_string())
}

/// What one tool call produced.
struct Call {
    turn: String,
    conv: String,
    reply: String,
    took: Duration,
}

fn call(adapter: &ChannelHttpProcess, args: Value) -> Result<Call> {
    let conv = unique("ec-conv");
    let started = Instant::now();
    let reply = adapter.say(
        NATIVE_USER,
        &conv,
        &format!("CALL_TOOL:{TOOL}:{args}"),
        &unique("ec-key"),
    )?;
    let took = started.elapsed();
    Ok(Call {
        turn: turn_of(&conv)?,
        conv,
        reply,
        took,
    })
}

/// The admin row for the dropped call: asserts every field the spec names.
fn check_row(row: &Value, pod_ips: &[String], turn: &str) -> Result<()> {
    ensure!(row["source"] == "cni", "source: {row}");
    ensure!(row["reason"] == "network_policy", "reason: {row}");
    ensure!(row["entry"] == "cni", "entry: {row}");
    ensure!(row["turn_id"] == turn, "turn_id: {row}");
    ensure!(row["tool"] == TOOL, "tool: {row}");
    ensure!(
        row["count"].as_i64().is_some_and(|c| c >= 1),
        "count: {row}"
    );
    let job_id = row["job_id"].as_str().context("job_id missing")?;
    ensure!(
        row["scope"] == format!("job:{job_id}").as_str(),
        "scope: {row}"
    );
    let dest = row["dest"].as_str().unwrap_or_default();
    ensure!(
        pod_ips.iter().any(|ip| dest == format!("{ip}:9003")),
        "dest {dest} is not one of the coordinator pod IPs {pod_ips:?} on 9003: {row}"
    );
    Ok(())
}

/// The E2 tag on the failed call, in the activity view and in the persisted transcript.
fn check_tag(admin: &AdminSession, c: &Call) -> Result<()> {
    let finished = wait_until(
        "the dropped call's tool.finished",
        Duration::from_secs(30),
        Duration::from_millis(500),
        || Ok(finished_events(admin, &c.turn)?.into_iter().next()),
        || format!("{:?}", finished_events(admin, &c.turn)),
    )?;
    eprintln!("dropped tool.finished: {finished}");
    ensure!(
        finished["ok"] == false,
        "the dropped call is not failed: {finished}"
    );
    let denied = &finished["egress_denied"];
    ensure!(
        denied["count"].as_i64().is_some_and(|n| n >= 1),
        "egress_denied.count: {finished}"
    );
    let items = denied["items"].as_array().context("egress_denied.items")?;
    ensure!(
        items
            .iter()
            .any(|i| i["reason"] == "network_policy" && i["source"] == "cni"),
        "no cni/network_policy item: {denied}"
    );
    ensure!(
        items.iter().all(|i| i.get("dest").is_none()),
        "dest at status level: {denied}"
    );
    let results = persisted_tool_results(&c.conv)?;
    eprintln!("persisted dropped tool results: {results:?}");
    ensure!(
        results.iter().any(|t| t.trim_end().ends_with(NOTE)),
        "no persisted tool result ends with the note: {results:?}"
    );
    Ok(())
}

#[test]
fn a_cni_drop_is_read_from_hubble_listed_and_tags_the_failed_call() -> Result<()> {
    ensure_control_plane()?;
    let _ring = shared_ring();
    // Declared first, so it drops LAST: the adapter and port-forward below are gone before the coordinator rolls back.
    let component = ReaderComponent {
        overlay: ensure_overlay_matches_live_mode()?,
    };
    let _restore = Restore;
    Restore::sweep();
    component.apply()?;
    let credential =
        seed_e2e_fixture(CHANNEL, USER, &[TOOL], &[(TOOL, IMAGE, "echo-passthrough")])?;
    psql_scalar(&format!(
        "UPDATE tool_manifest SET image = '{IMAGE}' WHERE name = '{TOOL}'"
    ))?;
    let credential_file = write_temp_credential("egress-cni", &credential);
    let _credential_guard = TempFile(credential_file.clone());
    let binary = channel_http_binary()?;
    let pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start(
        &binary,
        &format!("http://127.0.0.1:{}", pf.local_port),
        CHANNEL,
        &credential_file,
    )?;
    let admin = admin_session(ADMIN, ADMIN_PW)?;

    // Positive control: a call through the broker is admitted and never tagged.
    let control = call(&adapter, json!({ "path": "/get" }))?;
    ensure!(
        control.reply.contains("\"headers\"") && !control.reply.contains("request failed"),
        "the control through the broker failed: {}",
        control.reply
    );

    let coord_ip = jsonpath(
        &["-n", NAMESPACE, "get", "svc", "coordinator"],
        "{.spec.clusterIP}",
    )?;
    let pod_ips: Vec<String> = jsonpath(
        &["-n", NAMESPACE, "get", "pods", "-l", "app=coordinator"],
        "{.items[*].status.podIP}",
    )?
    .split_whitespace()
    .map(str::to_string)
    .collect();
    ensure!(
        !coord_ip.is_empty() && !pod_ips.is_empty(),
        "no coordinator ClusterIP / pod IPs"
    );

    let dropped = call(
        &adapter,
        json!({ "url": format!("http://{coord_ip}:9003/") }),
    )?;
    eprintln!("dropped call took {:?}: {}", dropped.took, dropped.reply);
    ensure!(
        dropped.reply.contains("request failed") && dropped.reply.contains("tcp connect error"),
        "the direct call did not die at the connect: {}",
        dropped.reply
    );

    let row = wait_until(
        "the cni event for the turn",
        Duration::from_secs(30),
        Duration::from_millis(500),
        || {
            Ok(events_of(&admin, &dropped.turn, Some("cni"))?
                .into_iter()
                .next())
        },
        || format!("{:?}", events_of(&admin, &dropped.turn, None)),
    )?;
    eprintln!("cni egress event row: {row}");
    check_row(&row, &pod_ips, &dropped.turn)?;
    check_tag(&admin, &dropped)?;

    // The control: no event, no tag, no note.
    let control_rows = events_of(&admin, &control.turn, None)?;
    ensure!(
        control_rows.is_empty(),
        "an admitted request produced events: {control_rows:?}"
    );
    let control_finished = finished_events(&admin, &control.turn)?;
    ensure!(
        !control_finished.is_empty(),
        "the control has no tool.finished"
    );
    for f in &control_finished {
        ensure!(f.get("egress_denied").is_none(), "control tagged: {f}");
    }
    for t in persisted_tool_results(&control.conv)? {
        ensure!(
            !t.contains("[network:"),
            "control result carries a note: {t}"
        );
    }
    if dropped.took > Duration::from_secs(60) {
        bail!("the dropped call took {:?}", dropped.took);
    }
    Ok(())
}

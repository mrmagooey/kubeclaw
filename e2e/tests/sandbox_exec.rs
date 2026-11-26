//! Sandbox exec end to end (docs/specs/2026-11-26-v2-sandbox-exec.md section 5). Vehicle: `tool-sandbox-fixture:e2e`, an alpine image whose
//! busybox supplies `/bin/cat`, `/bin/echo` and `/usr/bin/wget`; the `kubeclaw-exec-install` init container supplies the executor. Two
//! sandboxes are seeded straight into `sandbox_manifest` with SQL (the admin route requires a digest-pinned image and the fixture is the
//! locally built `:e2e` tag; the harness widens `sandbox_manifest_image_check`, as it does for tools; the admin routes are covered by the
//! coordinator integration tests): `box-none` (`network: none`) and `box-broker` (`network: broker`), both with the allowlist
//! `/bin/cat /usr/bin/wget /bin/echo` and `approval: always`. Both are granted `invoke sandbox:<name>` to the principal and the
//! channel instance (`--grant`). The model-facing tool `kubeclaw/sandbox_exec` is offered because the e2e overlay
//! (e2e/manifests/kustomization.yaml) sets `KUBECLAW_SANDBOX_EXEC=true` on the coordinator; with no sandbox granted nothing changes for
//! any other suite, so no restart or per-test env toggle is needed. A Drop guard deletes the sandboxes, grants and conversations and
//! ALWAYS restores the NetworkPolicy `kubeclaw-sandbox-deny` (the delete/restore case). Needs the images from `cd e2e && ./cluster-up.sh`;
//! the tests share one channel (`SERIAL`).
mod support;

use std::collections::BTreeSet;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, ensure, Context, Result};
use serde_json::{json, Value};
use support::*;

static SERIAL: Mutex<()> = Mutex::new(());

const USER: &str = "sandbox-user";
const NATIVE_USER: &str = "e2e-user";
const CHANNEL: &str = "sandbox-http";
const IMAGE: &str = "tool-sandbox-fixture:e2e";
const NONE: &str = "box-none";
const BROKER: &str = "box-broker";
const TOOL: &str = "kubeclaw/sandbox_exec";
const POLICY: &str = "kubeclaw-sandbox-deny";
const BUDGET: Duration = Duration::from_secs(60);

/// Deletes what the suite created, pass or fail, and puts the deny policy back if a test removed it.
struct Restore {
    policy: Option<String>,
}

impl Restore {
    fn sweep(&self) {
        for sql in [
            format!("DELETE FROM sandbox_manifest WHERE name IN ('{NONE}', '{BROKER}')"),
            format!("DELETE FROM role WHERE name LIKE 'e2e-fixture-sandbox:{NONE}-%' OR name LIKE 'e2e-fixture-sandbox:{BROKER}-%'"),
            format!("DELETE FROM role_permission WHERE verb = 'invoke' AND resource IN ('sandbox:{NONE}', 'sandbox:{BROKER}')"),
            format!("DELETE FROM conversation WHERE channel_instance_id = '{CHANNEL}'"),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("sandbox_exec cleanup failed ({sql}): {e:#}");
            }
        }
        if let Some(manifest) = &self.policy {
            restore_policy(manifest);
        }
    }
}

impl Drop for Restore {
    fn drop(&mut self) {
        self.sweep();
    }
}

/// Re-applies the saved NetworkPolicy when it is missing (idempotent: a present policy is left alone).
fn restore_policy(manifest: &str) {
    let present = kubectl(&["-n", NAMESPACE, "get", "networkpolicy", POLICY, "--ignore-not-found", "-o", "name"]);
    if matches!(&present, Ok(out) if !out.trim().is_empty()) {
        return;
    }
    if let Err(e) = kubectl_apply(manifest) {
        eprintln!("RESTORE FAILED for NetworkPolicy {POLICY}: {e:#}; run `kubectl apply -k e2e/manifests` to put it back");
    }
}

/// The shipped deny policy (matches deploy/base/networkpolicy.yaml): no rules, so it denies all egress and ingress for `kubeclaw.io/sandbox: none`.
fn default_policy() -> String {
    json!({
        "apiVersion": "networking.k8s.io/v1",
        "kind": "NetworkPolicy",
        "metadata": {"name": POLICY, "namespace": NAMESPACE},
        "spec": {
            "podSelector": {"matchLabels": {"kubeclaw.io/sandbox": "none"}},
            "policyTypes": ["Egress", "Ingress"]
        }
    })
    .to_string()
}

/// The deny policy as a re-appliable manifest (cluster-assigned metadata dropped).
fn saved_policy() -> Result<String> {
    // A crashed earlier run may have left the policy deleted: fall back to the embedded default instead of failing the suite.
    let present = kubectl(&["-n", NAMESPACE, "get", "networkpolicy", POLICY, "--ignore-not-found", "-o", "name"])?;
    if present.trim().is_empty() {
        return Ok(default_policy());
    }
    let raw = kubectl(&["-n", NAMESPACE, "get", "networkpolicy", POLICY, "-o", "json"])
        .with_context(|| format!("reading the NetworkPolicy {POLICY}"))?;
    let v: Value = serde_json::from_str(&raw).context("NetworkPolicy JSON")?;
    let mut meta = json!({"name": POLICY});
    if let Some(labels) = v["metadata"].get("labels") {
        meta["labels"] = labels.clone();
    }
    Ok(json!({"apiVersion": "networking.k8s.io/v1", "kind": "NetworkPolicy", "metadata": meta, "spec": v["spec"]}).to_string())
}

struct Env {
    adapter: ChannelHttpProcess,
    _coord_pf: PortForward,
    restore: Restore,
    _serial: std::sync::MutexGuard<'static, ()>,
}

fn sandbox_manifest(name: &str, network: &str) -> Value {
    json!({
        "name": name,
        "image": IMAGE,
        "description": format!("e2e fixture sandbox ({network} network)"),
        "commands": {"mode": "allowlist", "allow": ["/bin/cat", "/usr/bin/wget", "/bin/echo"]},
        "network": network,
        "approval": "always",
        "limits": {"timeout_seconds": 30, "cpu": "1", "memory": "512Mi", "output_max_bytes": 262144, "work_mib": 256}
    })
}

impl Env {
    fn start() -> Result<Self> {
        ensure_control_plane()?;
        let serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
        let _ring = shared_ring();
        let policy = saved_policy()?;
        let restore = Restore { policy: Some(policy.clone()) };
        // A previous failed run may have left the policy deleted: put it back first.
        restore_policy(&policy);
        restore.sweep();
        let credential = seed_e2e_fixture_with_capability(
            CHANNEL,
            USER,
            &[&format!("sandbox:{NONE}"), &format!("sandbox:{BROKER}")],
            &[],
        )?;
        for (name, network) in [(NONE, "none"), (BROKER, "broker")] {
            let m = sandbox_manifest(name, network);
            let tag = psql_scalar(&format!(
                "INSERT INTO sandbox_manifest (name, image, description, commands, network, credentials, limits, approval) \
                 VALUES ('{name}', '{IMAGE}', '{}', '{}'::jsonb, '{network}', '{{}}', '{}'::jsonb, 'always')",
                m["description"].as_str().unwrap_or_default().replace('\'', "''"),
                m["commands"],
                m["limits"],
            ))?;
            ensure!(tag == "INSERT 0 1", "seeding sandbox {name}: unexpected psql tag {tag:?}");
        }
        let credential_file = write_temp_credential("sandbox-exec", &credential);
        let binary = channel_http_binary()?;
        let coord_pf = PortForward::start("coordinator", 9000)?;
        let adapter = ChannelHttpProcess::start(
            &binary,
            &format!("http://127.0.0.1:{}", coord_pf.local_port),
            CHANNEL,
            &credential_file,
        )?;
        Ok(Env { adapter, _coord_pf: coord_pf, restore, _serial: serial })
    }

    /// Posts the model's tool call as the fixture user on a fresh conversation; the handle yields the turn's final text.
    fn bg(&self, conv: &str, args: &Value) -> std::thread::JoinHandle<Result<String>> {
        self.adapter.say_in_background(NATIVE_USER, conv, &format!("CALL_TOOL:{TOOL}:{args}"), &unique("sbx-key"))
    }

    fn prompts(&self) -> Result<Vec<String>> {
        Ok(self
            .adapter
            .unsolicited()?
            .iter()
            .filter_map(|e| e["text"].as_str())
            .filter(|t| t.starts_with("Approval needed:") && t.contains(&format!("the tool {TOOL} with these arguments:")))
            .map(str::to_string)
            .collect())
    }

    /// Waits for a new approval prompt past the first `seen`; returns its text.
    fn wait_prompt(&self, seen: usize, budget: Duration) -> Result<Option<String>> {
        let deadline = Instant::now() + budget;
        loop {
            if let Some(p) = self.prompts()?.into_iter().nth(seen) {
                return Ok(Some(p));
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(300));
        }
    }

    /// The owner's reply to a command (`/approve CODE`) on the conversation of the pending turn.
    fn command(&self, conv: &str, text: &str) -> Result<String> {
        let (status, body) = self.adapter.say_raw(NATIVE_USER, conv, text, &unique("sbx-key"))?;
        ensure!(status < 500, "{text:?}: HTTP {status}: {body}");
        let last = parse_sse_events(&body).pop().unwrap_or(Value::Null);
        Ok(format!("{} {}", last["text"].as_str().unwrap_or_default(), last["error"].as_str().unwrap_or_default()).trim().to_string())
    }

    /// One call that the approval gate holds: waits for its prompt, approves it, and returns (prompt, final text).
    fn approved(&self, args: &Value) -> Result<(String, String)> {
        let seen = self.prompts()?.len();
        let conv = unique("sbx-conv");
        let h = self.bg(&conv, args);
        let prompt = self
            .wait_prompt(seen, BUDGET)?
            .ok_or_else(|| anyhow!("no approval prompt for {args} within {BUDGET:?}"))?;
        let code = approval_prompt_code(&prompt);
        ensure!(code.len() == 6, "no code in the prompt: {prompt:?}");
        let reply = self.command(&conv, &format!("/approve {code}"))?;
        ensure!(reply.contains("Approved."), "approve reply: {reply:?}");
        let text = h.join().map_err(|_| anyhow!("turn thread panicked"))??;
        Ok((prompt, text))
    }
}

/// The names of the sandbox workloads. Foreground Jobs are reaped and `kubeclaw.io/source=sandbox` is only on the pod template, so query
/// pods (by source or by tool label) and Jobs. This is a secondary check: the primary proof that a call was not admitted is that no
/// approval prompt appeared (approval is always required, so any admitted call prompts).
fn sandbox_jobs() -> Result<BTreeSet<String>> {
    let mut names = BTreeSet::new();
    for (kind, selector) in [
        ("pods", "kubeclaw.io/source=sandbox"),
        ("pods", "kubeclaw.io/tool=sandbox-box-none"),
        ("jobs", "kubeclaw.io/tool=sandbox-box-none"),
        ("jobs", "kubeclaw.io/source=sandbox"),
    ] {
        let out = kubectl(&["-n", NAMESPACE, "get", kind, "-l", selector, "-o", "name"])?;
        names.extend(out.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string));
    }
    Ok(names)
}

fn call(sandbox: &str, argv: &[&str], stdin: Option<&str>) -> Value {
    let mut v = json!({"sandbox": sandbox, "argv": argv});
    if let Some(s) = stdin {
        v["stdin"] = json!(s);
    }
    v
}

const BROKER_URL: &str = "http://broker.kubeclaw-e2e.svc.cluster.local:8443/";
/// What busybox wget prints when the name or the connection fails (a blocked network), as opposed to an HTTP answer.
const NETWORK_FAILURES: [&str; 4] = ["bad address", "timed out", "can't connect", "Connection refused"];

#[test]
fn cat_with_stdin_runs_after_approval_with_the_resolved_command() -> Result<()> {
    let env = Env::start()?;
    let (prompt, text) = env.approved(&call(NONE, &["cat"], Some("hello-sandbox")))?;
    // The bare name resolves by unique allowlist basename BEFORE approval: the approver sees the absolute path.
    ensure!(prompt.contains("/bin/cat"), "the prompt should show the resolved argv: {prompt:?}");
    ensure!(prompt.contains(NONE), "the prompt should name the sandbox: {prompt:?}");
    ensure!(text.contains("hello-sandbox"), "cat should echo its stdin: {text:?}");
    ensure!(!text.contains("exit "), "cat exited non-zero: {text:?}");
    Ok(())
}

#[test]
fn a_command_outside_the_allowlist_is_refused_and_no_job_is_created() -> Result<()> {
    let env = Env::start()?;
    // A first, valid call proves the sandbox runs, so the comparison below is not vacuous.
    let (_p, ok) = env.approved(&call(NONE, &["echo", "control"], None))?;
    ensure!(ok.contains("control"), "the control call failed: {ok:?}");
    let jobs_before = sandbox_jobs()?;
    let prompts_before = env.prompts()?.len();
    let text = env.adapter.say(
        NATIVE_USER,
        &unique("sbx-conv"),
        &format!("CALL_TOOL:{TOOL}:{}", call(NONE, &["/bin/sh", "-c", "id"], None)),
        &unique("sbx-key"),
    )?;
    ensure!(!text.contains("uid="), "the refused command ran: {text:?}");
    ensure!(text.contains("/bin/cat"), "the refusal should list the allowed commands: {text:?}");
    ensure!(env.prompts()?.len() == prompts_before, "a refused command must not prompt");
    let created: Vec<String> = sandbox_jobs()?.difference(&jobs_before).cloned().collect();
    ensure!(created.is_empty(), "the refused call created {created:?}");
    Ok(())
}

#[test]
fn the_broker_url_is_blocked_from_a_none_sandbox_and_reachable_from_a_broker_sandbox() -> Result<()> {
    let env = Env::start()?;
    // -T 5 keeps a DNS failure well under the 30 s sandbox timeout.
    let argv = ["wget", "-T", "5", "-O", "-", BROKER_URL];
    let (_p, blocked) = env.approved(&call(NONE, &argv, None))?;
    ensure!(blocked.contains("exit "), "wget from the none sandbox should fail (isError result, `exit N`): {blocked:?}");
    ensure!(blocked.contains("wget:"), "expected a wget error on stderr: {blocked:?}");
    ensure!(
        blocked.contains("bad address") || blocked.contains("timed out"),
        "expected a DNS or connect-timeout failure from the none sandbox: {blocked:?}"
    );

    // The control: the same URL from the broker-network sandbox gets an answer (success or an HTTP error), never a connect or DNS failure.
    let (_p, reached) = env.approved(&call(BROKER, &argv, None))?;
    // Positive evidence of reachability: an HTTP answer (busybox prints `server returned error`) or a clean exit (no `exit ` at all).
    ensure!(
        reached.contains("server returned error") || !reached.contains("exit "),
        "the broker sandbox gave no sign of an HTTP answer: {reached:?}"
    );
    for f in NETWORK_FAILURES {
        ensure!(!reached.contains(f), "the broker sandbox could not reach {BROKER_URL} ({f}): {reached:?}");
    }
    Ok(())
}

/// A box-none call that is expected to be refused before any prompt. `Ok(Some(text))` is the refusal; `Ok(None)` means the call was admitted
/// (an approval prompt appeared and was denied), so the policy cache has not expired yet.
fn probe_refused(env: &Env) -> Result<Option<String>> {
    let seen = env.prompts()?.len();
    let conv = unique("sbx-conv");
    let h = env.bg(&conv, &call(NONE, &["echo", "probe"], None));
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if h.is_finished() {
            let text = h.join().map_err(|_| anyhow!("turn thread panicked"))??;
            return Ok(Some(text));
        }
        if let Some(prompt) = env.wait_prompt(seen, Duration::from_millis(1)).ok().flatten() {
            let code = approval_prompt_code(&prompt);
            env.command(&conv, &format!("/deny {code}"))?;
            let _ = h.join();
            return Ok(None);
        }
        if Instant::now() >= deadline {
            bail!("a probe call neither finished nor prompted within 15 s");
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

#[test]
fn deleting_the_deny_policy_refuses_none_sandboxes_and_restoring_it_re_enables_them() -> Result<()> {
    let env = Env::start()?;
    // Before: the policy exists and a call works.
    let (_p, before) = env.approved(&call(NONE, &["echo", "before"], None))?;
    ensure!(before.contains("before"), "the control call failed: {before:?}");

    kubectl(&["-n", NAMESPACE, "delete", "networkpolicy", POLICY, "--wait=true"])?;
    // The coordinator caches a positive answer for 30 s and a negative one for 5 s, so allow 45 s.
    let started = Instant::now();
    let refusal = loop {
        if let Some(text) = probe_refused(&env)? {
            break text;
        }
        ensure!(started.elapsed() < Duration::from_secs(45), "box-none was still admitted 45 s after the policy was deleted");
        std::thread::sleep(Duration::from_secs(2));
    };
    // Either the call raced the check (`the sandbox network policy is missing`) or listing already hides box-none, so step-9 authorization says `no such sandbox`.
    ensure!(
        refusal.contains("the sandbox network policy is missing") || refusal.contains("no such sandbox"),
        "unexpected refusal text: {refusal:?}"
    );
    ensure!(!refusal.contains("tool result received: probe"), "the probe command ran: {refusal:?}");

    // Restore (the Drop guard also does this if an assertion above fails) and wait for the negative cache (5 s) to expire.
    restore_policy(env.restore.policy.as_deref().expect("saved policy"));
    let started = Instant::now();
    loop {
        let seen = env.prompts()?.len();
        let conv = unique("sbx-conv");
        let h = env.bg(&conv, &call(NONE, &["echo", "restored-ok"], None));
        let deadline = Instant::now() + Duration::from_secs(15);
        let outcome = loop {
            if h.is_finished() {
                break None;
            }
            if let Some(prompt) = env.wait_prompt(seen, Duration::from_millis(1)).ok().flatten() {
                break Some(prompt);
            }
            ensure!(Instant::now() < deadline, "a call after the restore neither finished nor prompted within 15 s");
            std::thread::sleep(Duration::from_millis(300));
        };
        match outcome {
            Some(prompt) => {
                let code = approval_prompt_code(&prompt);
                let reply = env.command(&conv, &format!("/approve {code}"))?;
                ensure!(reply.contains("Approved."), "approve reply: {reply:?}");
                let text = h.join().map_err(|_| anyhow!("turn thread panicked"))??;
                ensure!(text.contains("restored-ok"), "the call after the restore did not run: {text:?}");
                break;
            }
            None => {
                let _ = h.join();
                ensure!(started.elapsed() < Duration::from_secs(30), "box-none was still refused 30 s after the restore");
                std::thread::sleep(Duration::from_secs(2));
            }
        }
    }
    Ok(())
}

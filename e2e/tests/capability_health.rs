//! G6c end to end (docs/specs/2026-10-08-v2-capability-health.md section 15.3): a dedicated reference capability in its OWN
//! namespace under its OWN name (never the shared `echo` Deployment, never the `kubeclaw-e2e-ext` namespace of
//! workload_identity.rs / capability_credentials.rs) is scaled to zero and back. The prober marks it `unreachable`, turns
//! stay fast because the breaker does not dial it, and it returns to `healthy` and its tool returns after scale-up.
//! Needs the images from `cd e2e && ./cluster-up.sh` (checked by `capability_health_configured`). The overlay sets the test-only
//! KUBECLAW_CAPABILITY_PROBE_INTERVAL_SECS (10 s instead of 30 s; checked by `ticks::ensure_overlay_ticks`), and every health wait is
//! a budget of N probes derived from it (`ticks::probe_ticks`) plus fixed slack, polled; the waits end as soon as the state is seen.
mod support;

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use support::*;

static SERIAL: Mutex<()> = Mutex::new(());

const NS: &str = "kubeclaw-e2e-health";
/// Not `health-external`: capability names are `^[a-z0-9_]+$` (the manifest schema).
const CAP: &str = "health_external";
const ENDPOINT: &str = "http://capability-external.kubeclaw-e2e-health.svc.cluster.local:8080/mcp";
const DIGEST: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
const ADMIN: &str = "ch-admin";
const ADMIN_PW: &str = "ch-admin-password-1";
/// The shared reference `echo` capability (deployed by the overlay): the sibling whose tools must stay offered while
/// `health_external` is unreachable (the positive control of the breaker).
const SIBLING_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";
const CHANNEL: &str = "http-e2e-health";
const USER: &str = "health-user";
/// The native identity `seed-e2e-fixture` links to the principal (fixed by the seeder): any other `say` user is
/// unresolved -> anonymous -> refused with "no access on this channel".
const NATIVE_USER: &str = "e2e-user";
/// Fixed slack on top of the probe-derived budgets: endpoint propagation after a scale, pod start-up, a loaded node.
const HEALTH_SLACK: Duration = Duration::from_secs(30);
/// Pod termination on top of that for a scale to zero (the Service endpoint goes when the pod starts terminating; this covers a
/// slow removal).
const SCALE_DOWN_SLACK: Duration = Duration::from_secs(30);

/// Budget for `n` consecutive probe outcomes (n x (max jittered gap + probe timeout)) plus `HEALTH_SLACK`.
fn within_probes(n: u32) -> Duration {
    ticks::probe_ticks(n) + HEALTH_SLACK
}

/// Three failures make a capability `unreachable` (spec section 7; opportunistic failures from turns only make it sooner).
fn unreachable_budget() -> Duration {
    within_probes(3) + SCALE_DOWN_SLACK
}

/// A LEGACY registration (no `workload`): the probe works for every capability, no service principal needed.
fn manifest() -> Value {
    json!({
        "name": CAP, "image": format!("registry.example/capability-external@sha256:{DIGEST}"),
        "endpoint": ENDPOINT, "credentials": [], "hooks": []
    })
}

fn tmp_json(name: &str, v: &Value) -> std::path::PathBuf {
    let p = std::env::temp_dir().join(format!("kubeclaw-e2e-ch-{name}-{}.json", std::process::id()));
    std::fs::write(&p, v.to_string()).expect("write temp json");
    p
}

/// The G6a vehicle with its namespace and the capability name it pins `aud` to rewritten (the vehicle verifies `aud` ==
/// `KUBECLAW_CAPABILITY_NAME`, and the probe token's `aud` is the registered name).
fn vehicle_yaml() -> Result<String> {
    let yaml = include_str!("../manifests/capability-external.yaml")
        .replace("kubeclaw-e2e-ext", NS)
        .replace("value: \"external\"", &format!("value: \"{CAP}\""));
    ensure!(
        yaml.contains(&format!("value: \"{CAP}\"")) && yaml.contains(&format!("namespace: {NS}")),
        "the vehicle manifest no longer has the shape this test rewrites"
    );
    Ok(yaml)
}

/// The namespace, the label, the vehicle and the reference NetworkPolicy: created once per run.
fn health_ready() -> Result<()> {
    static READY: OnceLock<Result<(), String>> = OnceLock::new();
    READY
        .get_or_init(|| {
            (|| -> Result<()> {
                let _ = kubectl(&["delete", "namespace", NS, "--ignore-not-found", "--wait=true", "--timeout=120s"]);
                kubectl(&["create", "namespace", NS])?;
                kubectl(&["label", "namespace", NS, "kubeclaw.io/capability-namespace=true"])?;
                kubectl_apply_in(NS, &vehicle_yaml()?)?;
                let policy = include_str!("../../deploy/reference/capability-namespace-networkpolicy.yaml")
                    .replace("KUBECLAW_NS", NAMESPACE)
                    .replace("CAPABILITY_PORT", "8080");
                kubectl_apply_in(NS, &policy)?;
                kubectl(&["-n", NS, "rollout", "status", "deployment/capability-external", "--timeout=240s"])?;
                Ok(())
            })()
            .map_err(|e| format!("{e:#}"))
        })
        .clone()
        .map_err(|e| anyhow::anyhow!(e))
}

struct Env {
    // Field order is drop order: the adapter process dies before its port-forward and the admin session, then the vehicle
    // is restored, and only then is the serial lock released.
    adapter: ChannelHttpProcess,
    _coord_pf: PortForward,
    admin: AdminSession,
    // Declared BEFORE `_serial`, so it drops first: the vehicle is scaled back up while this test still holds the lock,
    // and the next test (which waits on the lock) always finds it scaled up.
    _restore: ScaleUpOnDrop,
    _serial: std::sync::MutexGuard<'static, ()>,
}

/// Restore guard: scales the vehicle back to one replica even when a test failed between `scale(0)` and `scale(1)`.
struct ScaleUpOnDrop;

impl Drop for ScaleUpOnDrop {
    fn drop(&mut self) {
        if let Err(e) = scale(1) {
            eprintln!("WARNING: could not restore {CAP} to one replica: {e:#}");
        }
    }
}

fn cli(admin: &AdminSession, args: &[&str]) -> Result<String> {
    let mut full = args.to_vec();
    full.extend(["--token", &admin.token]);
    let (ok, out, err) = run_admin_cli(&admin.binary, &admin.addr, &full, None)?;
    ensure!(ok, "kubeclaw-admin {args:?} failed: {err}");
    Ok(out)
}

/// Fails fast with the instruction when the cluster predates G6c: the deployed coordinator image must serve `health` in the
/// registry API (and run the prober). The overlay and the images are applied only at cluster-up; no overlay setting is new.
fn capability_health_configured(admin: &AdminSession) -> Result<()> {
    let list = admin.json(&["registry", "list", "capability"])?;
    let ok = list
        .as_array()
        .is_some_and(|a| !a.is_empty() && a.iter().all(|e| e["health"]["status"].is_string()));
    ensure!(
        ok,
        "PRECONDITION: GET /admin/registry/capabilities carries no `health` object ({list}): the deployed coordinator image predates G6c -- `cd e2e && ./cluster-up.sh`"
    );
    Ok(())
}

fn env() -> Result<Env> {
    let serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let _ring = shared_ring();
    let admin = admin_session(ADMIN, ADMIN_PW)?;
    ticks::ensure_overlay_ticks()?;
    health_ready()?;
    // A PUT is a full replace and RESETS health to `unknown` (decision 8): every test starts from a clean state.
    snapshot_echo_registration(&admin);
    let file = tmp_json("manifest", &manifest());
    let put = cli(&admin, &["registry", "put", "capability", "--file", file.to_str().unwrap()]);
    let _ = std::fs::remove_file(&file);
    put?;
    capability_health_configured(&admin)?;
    let grant = format!("capability:{CAP}");
    let credential = seed_e2e_fixture_with_capability_and(
        CHANNEL,
        USER,
        &[grant.as_str(), "capability:echo"],
        &[("echo", SIBLING_ENDPOINT, &[])],
        &[],
    )?;
    let credential_file = write_temp_credential("health", &credential);
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start(
        &channel_http_binary()?,
        &format!("http://127.0.0.1:{}", coord_pf.local_port),
        CHANNEL,
        &credential_file,
    )?;
    Ok(Env { adapter, _coord_pf: coord_pf, admin, _restore: ScaleUpOnDrop, _serial: serial })
}

/// The shared `echo` registration as it was before this file touched it (`None`: it was not registered). The fixture seed
/// below re-registers `echo` WITHOUT hooks; `zz_teardown` puts the original back so later files see what they expect.
static ECHO_ORIGINAL: OnceLock<Option<Value>> = OnceLock::new();

fn snapshot_echo_registration(admin: &AdminSession) {
    ECHO_ORIGINAL.get_or_init(|| {
        admin.json(&["registry", "get", "capability", "--name", "echo"]).ok().map(|mut v| {
            if let Some(o) = v.as_object_mut() {
                o.remove("health"); // served, not part of the manifest
            }
            v
        })
    });
}

fn restore_echo_registration(admin: &AdminSession) {
    let Some(original) = ECHO_ORIGINAL.get() else { return };
    let result = match original {
        Some(manifest) => {
            let file = tmp_json("echo", manifest);
            let r = cli(admin, &["registry", "put", "capability", "--file", file.to_str().unwrap()]);
            let _ = std::fs::remove_file(&file);
            r
        }
        None => cli(admin, &["registry", "delete", "capability", "--name", "echo"]),
    };
    if let Err(e) = result {
        eprintln!("WARNING: could not restore the echo registration: {e:#}");
    }
}

fn health(env: &Env) -> Result<Value> {
    let v = env.admin.json(&["registry", "get", "capability", "--name", CAP])?;
    ensure!(v.get("health").is_some(), "no `health` member in {v}");
    Ok(v["health"].clone())
}

fn wait_status(env: &Env, want: &str, budget: Duration) -> Result<Value> {
    wait_until(
        &format!("health.status == {want:?}"),
        budget,
        ticks::SLOW_POLL,
        || {
            let h = health(env)?;
            Ok((h["status"] == want).then_some(h))
        },
        || format!("{:?}", health(env).ok()),
    )
}

fn scale(replicas: u32) -> Result<()> {
    kubectl(&["-n", NS, "scale", "deployment/capability-external", &format!("--replicas={replicas}")])?;
    if replicas > 0 {
        kubectl(&["-n", NS, "rollout", "status", "deployment/capability-external", "--timeout=240s"])?;
    }
    Ok(())
}

/// One turn through the channel: the final text and how long the whole turn took.
fn turn(env: &Env, text: &str) -> Result<(String, Duration)> {
    let started = Instant::now();
    let out = env.adapter.say(NATIVE_USER, &unique("conv-health"), text, &unique("hk"))?;
    Ok((out, started.elapsed()))
}

fn call_tool_text() -> String {
    format!("CALL_TOOL:{CAP}__reset_cache:{{}}")
}

// ---------- 1 ----------

#[test]
fn healthy_within_two_ticks() -> Result<()> {
    let env = env()?;
    scale(1)?;
    // The PUT in env() reset health to `unknown`; a probe in flight across the PUT is dropped (epoch), so two probes at most.
    let h = wait_status(&env, "healthy", within_probes(2))?;
    ensure!(h["consecutive_failures"] == 0, "{h}");
    ensure!(h["last_checked_at"].is_string() && h["last_ok_at"].is_string(), "timestamps are set: {h}");
    Ok(())
}

/// How many times the outage is set up before the dial control gives up.
const OUTAGE_ATTEMPTS: u32 = 3;

/// Scales the vehicle to zero and fires turns back to back (no log read in between, so no turn slot is lost) until the breaker
/// opens (`unreachable`) or the unreachable budget runs out, then counts the failed-dial lines once. The race is real: the
/// prober (and the turns' own failed dials) can open the breaker before any turn dials the dead endpoint. If the outage ended
/// without a counted line, the vehicle is scaled back up, waited healthy, and the outage repeated, up to `OUTAGE_ATTEMPTS` times.
/// Returns with the vehicle scaled to zero and at least one new failed-dial line logged.
fn outage_with_a_logged_turn_dial(env: &Env, is_failed_dial: impl Fn(&str) -> bool + Copy) -> Result<()> {
    let mut seen = Vec::new();
    for attempt in 1..=OUTAGE_ATTEMPTS {
        let before = count_matching_log_lines("coordinator", is_failed_dial)?;
        scale(0)?;
        let deadline = Instant::now() + unreachable_budget();
        let mut turns = 0u32;
        let last = loop {
            let _ = turn(env, "hello")?;
            turns += 1;
            let h = health(env)?;
            if h["status"] == "unreachable" || Instant::now() >= deadline {
                break h;
            }
        };
        let after = count_matching_log_lines("coordinator", is_failed_dial)?;
        if after > before {
            return Ok(());
        }
        seen.push(format!("attempt {attempt}: {turns} turns, no failed-dial line, health {last}"));
        eprintln!("capability_health: the dial control missed its window ({}); repeating the outage", seen.last().unwrap());
        scale(1)?;
        wait_status(env, "healthy", within_probes(2))?;
    }
    anyhow::bail!("no turn logged a failed dial of {CAP} before the breaker opened, in {OUTAGE_ATTEMPTS} outages: {seen:?}")
}

// ---------- 2 ----------

#[test]
fn i1_scaled_to_zero_becomes_unreachable_and_turns_stay_fast() -> Result<()> {
    let env = env()?;
    scale(1)?;
    wait_status(&env, "healthy", within_probes(2))?;
    // Positive control: while healthy, a turn reaches the capability's tool end to end.
    let (text, _) = turn(&env, &call_tool_text())?;
    ensure!(text.contains("reset_cache ok"), "the healthy capability's tool must work first: {text}");

    let is_failed_dial = |l: &str| l.contains("while listing tools") && l.contains(CAP);
    // Positive control for the absence assertion below: while the breaker is still closed (healthy/degraded), a turn DOES dial
    // the dead capability and the listing path logs the failed dial -- so the counter and the matcher can see it.
    outage_with_a_logged_turn_dial(&env, is_failed_dial)?;
    // 3 failures, one per probe, plus slack (opportunistic failures from turns would only make it sooner).
    let h = wait_status(&env, "unreachable", unreachable_budget())?;
    let err = h["last_error"].as_str().context("last_error is set")?;
    ensure!(["connect_refused", "timeout", "connection"].contains(&err), "unexpected last_error {err:?}: {h}");
    let shown = h.to_string();
    ensure!(!shown.contains(NS) && !shown.contains("svc.cluster.local"), "the served health must not leak the endpoint: {shown}");

    // The breaker: the capability is not dialled, so the turn is not stalled by it (the listing budget is 10 s).
    let dials_before = count_matching_log_lines("coordinator", is_failed_dial)?;
    let (reply, took) = turn(&env, "hello")?;
    ensure!(!reply.is_empty(), "the turn completed");
    ensure!(took < Duration::from_secs(8), "an unreachable capability must not stall the turn: took {took:?}");
    let (tool_reply, _) = turn(&env, &call_tool_text())?;
    ensure!(!tool_reply.contains("reset_cache ok"), "its tool is not offered while it is unreachable: {tool_reply}");
    // Positive control for that absence: the sibling's tool is still offered and works in the same state.
    let (sibling, _) = turn(&env, "CALL_TOOL:echo__echo:{\"text\":\"sibling-ctl\"}")?;
    ensure!(sibling.contains("sibling-ctl"), "the sibling capability's tool must still be offered: {sibling}");
    let dials_after = count_matching_log_lines("coordinator", is_failed_dial)?;
    ensure!(dials_after == dials_before, "the listing path logged a failed dial of {CAP}: the breaker did not skip it");
    Ok(())
}

// ---------- 3 ----------

#[test]
fn i2_scaled_back_becomes_healthy_and_tools_return() -> Result<()> {
    let env = env()?;
    scale(0)?;
    wait_status(&env, "unreachable", unreachable_budget())?;
    scale(1)?;
    // <= one jittered tick + the probe + start-up (documented bound, risk 227); two probes for a recovery racing a tick.
    let h = wait_status(&env, "healthy", within_probes(2))?;
    ensure!(h["consecutive_failures"] == 0, "{h}");
    // The admin view reads the leader's probe; another coordinator's breaker follows within about 5 s (RegistrySync's follower
    // reload, INSTALL "Per-coordinator limits"), and until then a turn it runs omits the tool ("unknown tool"). Bounded retry; on
    // one replica the first turn already has it.
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let text = loop {
        let (text, _) = turn(&env, &call_tool_text())?;
        if text.contains("reset_cache ok") || std::time::Instant::now() >= deadline {
            break text;
        }
        ensure!(text.contains("unknown tool"), "only a not-yet-reloaded coordinator omits the tool: {text}");
        std::thread::sleep(Duration::from_secs(2));
    };
    ensure!(text.contains("reset_cache ok"), "its tool returns after recovery: {text}");
    Ok(())
}

// ---------- 4 (named zz_ so it runs last) ----------

#[test]
fn zz_teardown_deletes_the_capability_and_the_namespace() -> Result<()> {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let admin = admin_session(ADMIN, ADMIN_PW)?;
    let _ = cli(&admin, &["registry", "delete", "capability", "--name", CAP]);
    restore_echo_registration(&admin);
    kubectl(&["delete", "namespace", NS, "--ignore-not-found", "--wait=true", "--timeout=120s"])?;
    Ok(())
}

// e2e/tests/broker_resilience.rs
//
// The broker's data plane under slow and oversized requests (docs/specs/2026-12-27-v2-broker-resilience.md; the operator's view is the
// INSTALL subsection "Rust data plane limits"). Every client here is a standing probe pod running curl or the image's busybox `nc`
// against the broker Service; a token is minted from the shared keyring, so no Job, chat turn or adapter is needed.
//
// Both data planes:
//   * `a_slow_header_client_is_cut_at_ten_seconds`: a partial request head is closed within 10 s to 15 s (on the Envoy plane this proves
//     `request_headers_timeout` on a real Envoy).
//   * `a_long_connect_tunnel_is_not_cut`: a CONNECT tunnel to the acme fixture is held over 60 s and still carries requests.
//   * `a_slow_upstream_response_is_not_cut`: an upstream answering after 20 s completes.
//   * `a_streamed_response_is_not_cut`: seven streamed responses over one keep-alive connection (over 60 s in all) complete.
//   * `a_single_response_over_sixty_seconds_is_not_cut`: one upstream response that takes 65 s completes (go-httpbin runs with
//     `-max-duration 90s`).
//   * `a_second_pods_call_still_succeeds_during_slow_connections`: one pod holds many partial heads and four stalled 8 MiB uploads (its whole
//     body share); a second pod's GET and POST calls (each of which the broker reports to the coordinator) succeed and the coordinator logs
//     no `registry_unavailable`.
// Rust plane only (each prints `SKIPPED:` and passes on the Envoy profile):
//   * `a_stalled_upload_returns_its_budget`, `one_token_cannot_exhaust_the_budget_for_another`, `a_trickled_body_is_cut_at_the_floor`,
//     `the_probes_answer_while_many_connections_are_held` (also the per-peer cap of 512), `the_pooled_client_idle_then_post_is_not_reset`,
//     `the_broker_pod_has_requests_and_limits`, `healthz_answers_on_the_health_port`.
// Envoy plane only (prints `SKIPPED:` on the Rust profile):
//   * `the_broker_container_keeps_its_figures_in_envoy_mode`.
//
// Known limits of this file. The 4096 connection cap cannot be lowered (it is a constant) and one pod cannot hold more than 512
// connections, so `the_probes_answer_while_many_connections_are_held` holds over the per-peer cap from one pod and proves the health
// listener, the restart count, a second pod's call and an established tunnel, not the global cap itself (the unit tests drive it). The
// health listener is reached through the API server's pod
// proxy because the broker's ingress policy admits only the proxy port from pods.
//
// Running on both planes: once on the default (Rust) profile and once on the Envoy profile (`KUBECLAW_E2E_DATA_PLANE=envoy`, overlay
// `e2e/manifests-envoy`), each time with `--test-threads=1`. `KUBECLAW_E2E_REQUIRE_PLANE=rust` or `envoy` makes a run whose profile is
// another plane fail (every test errors on a mismatched profile), and so does a skipped host-fixture test (`KUBECLAW_E2E_HOST_FIXTURES=0`).
// The tunnel cases reach the acme fixture (`api.acme.test:8443` through the `public-probe` entry), so this file runs on the fixture
// shard (e2e/gate/shard1-only.txt).
//
// Every test records the broker's restart count first and asserts it unchanged and the pod Ready at the end.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` (or cluster-refresh.sh) with the images built from this branch. Run with
// `--test-threads=1`. Never run without a dedicated e2e cluster.
mod support;

use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;
use support::*;

static SERIAL: Mutex<()> = Mutex::new(());

const ENTRY: &str = "echo-credentialed";
const PUBLIC_ENTRY: &str = "public-probe";
const TUNNEL_HOST: &str = "api.acme.test:8443";

fn broker_host() -> String {
    format!("broker.{NAMESPACE}.svc.cluster.local")
}

fn broker_url() -> String {
    format!("http://{}:8443", broker_host())
}

/// The attacker pod: a workload-labelled probe pod with the dynamic CA mounted.
fn attacker() -> ProbeSpec {
    ProbeSpec::curl(&[("kubeclaw.io/workload", "true")], true)
        .with_secret_mount("dynamic-ca", "/ca")
}

/// The control pod: another pod (a different label set makes a different standing pod), so the broker sees another peer address.
fn control() -> ProbeSpec {
    ProbeSpec::curl(
        &[
            ("kubeclaw.io/workload", "true"),
            ("kubeclaw.io/e2e-resilience", "control"),
        ],
        true,
    )
    .with_secret_mount("dynamic-ca", "/ca")
}

fn token(workload: &str, creds: &[&str]) -> Result<String> {
    support::mint(shared_ring(), workload, "e2e-resilience", creds, 600)
}

// ---------- plane and fixture gates ----------

fn required_plane() -> Result<Option<String>> {
    match std::env::var("KUBECLAW_E2E_REQUIRE_PLANE") {
        Err(_) => Ok(None),
        Ok(v) if v.is_empty() => Ok(None),
        Ok(v) if v == "rust" || v == "envoy" => Ok(Some(v)),
        Ok(v) => bail!("KUBECLAW_E2E_REQUIRE_PLANE is {v:?}; it must be `rust` or `envoy`"),
    }
}

/// True when this test runs on the current profile. A required plane that differs from the profile fails the run; a test for the other
/// plane prints `SKIPPED:` and returns false.
fn on_plane(want_envoy: Option<bool>) -> Result<bool> {
    if let Some(want) = required_plane()? {
        let have = if data_plane_is_envoy() {
            "envoy"
        } else {
            "rust"
        };
        ensure!(
            want == have,
            "KUBECLAW_E2E_REQUIRE_PLANE is {want} but this profile runs the {have} data plane (KUBECLAW_E2E_DATA_PLANE)"
        );
    }
    match want_envoy {
        Some(w) if w != data_plane_is_envoy() => {
            println!(
                "SKIPPED: this test is for the {} data plane (KUBECLAW_E2E_DATA_PLANE is {:?})",
                if w { "envoy" } else { "rust" },
                std::env::var("KUBECLAW_E2E_DATA_PLANE").ok()
            );
            Ok(false)
        }
        _ => Ok(true),
    }
}

/// False (after printing `SKIPPED:`) on a profile without host fixtures, unless a plane is required, which makes it an error.
fn fixtures() -> Result<bool> {
    if std::env::var("KUBECLAW_E2E_HOST_FIXTURES").ok().as_deref() == Some("0") {
        ensure!(
            required_plane()?.is_none(),
            "KUBECLAW_E2E_REQUIRE_PLANE is set but this profile has no host fixtures, so a tunnel test would skip"
        );
        println!(
            "SKIPPED: this profile has no host fixtures (the tunnel reaches the acme fixture)"
        );
        return Ok(false);
    }
    Ok(true)
}

// ---------- the broker pod ----------

fn broker_pod_json() -> Result<Value> {
    let out = kubectl(&[
        "-n",
        NAMESPACE,
        "get",
        "pod",
        "-l",
        "app=broker",
        "-o",
        "json",
    ])?;
    let v: Value = serde_json::from_str(&out).context("kubectl get pod was not JSON")?;
    ensure!(
        v["items"].as_array().map_or(0, Vec::len) == 1,
        "expected exactly one broker pod: {out}"
    );
    Ok(v["items"][0].clone())
}

fn broker_pod_name() -> Result<String> {
    Ok(broker_pod_json()?["metadata"]["name"]
        .as_str()
        .unwrap_or_default()
        .to_string())
}

/// The restart count of the `broker` container.
fn broker_restart_count() -> Result<u64> {
    let pod = broker_pod_json()?;
    pod["status"]["containerStatuses"]
        .as_array()
        .and_then(|cs| cs.iter().find(|c| c["name"] == "broker"))
        .and_then(|c| c["restartCount"].as_u64())
        .context("no restartCount for the broker container")
}

fn broker_ready() -> Result<bool> {
    let pod = broker_pod_json()?;
    Ok(pod["status"]["conditions"].as_array().is_some_and(|cs| {
        cs.iter()
            .any(|c| c["type"] == "Ready" && c["status"] == "True")
    }))
}

/// Records the restart count at the start; `finish` asserts it unchanged and the pod Ready.
struct Watch {
    pod: String,
    restarts: u64,
}

impl Watch {
    fn start() -> Result<Watch> {
        ensure_control_plane()?;
        Ok(Watch {
            pod: broker_pod_name()?,
            restarts: broker_restart_count()?,
        })
    }

    fn finish(&self) -> Result<()> {
        ensure!(
            broker_pod_name()? == self.pod,
            "the broker pod was replaced during the test"
        );
        ensure!(
            broker_restart_count()? == self.restarts,
            "the broker container restarted during the test (restartCount was {})",
            self.restarts
        );
        ensure!(
            broker_ready()?,
            "the broker pod is not Ready at the end of the test"
        );
        Ok(())
    }
}

/// The health listener's answer through the API server's pod proxy.
fn healthz() -> Result<String> {
    let pod = broker_pod_name()?;
    Ok(kubectl(&[
        "get",
        "--raw",
        &format!("/api/v1/namespaces/{NAMESPACE}/pods/{pod}:9008/proxy/healthz"),
    ])?
    .trim()
    .to_string())
}

// ---------- scripts run in a probe pod ----------

fn run(spec: &ProbeSpec, script: &str, t: &str, bound: u32) -> Result<String> {
    probe_exec_bounded(spec, script, &[("T", t)], bound)
}

/// The value of the line `KEY=value` of a script's output.
fn field<'a>(out: &'a str, key: &str) -> Option<&'a str> {
    out.lines()
        .find_map(|l| l.strip_prefix(&format!("{key}=")).map(str::trim))
}

fn num(out: &str, key: &str) -> Result<u64> {
    field(out, key)
        .and_then(|v| v.parse().ok())
        .with_context(|| format!("no numeric {key}= in: {out}"))
}

/// A background script run that is joined on every exit path: a test that returns early (an `ensure!`, a `?`) waits for the script to end
/// (each is bounded in the pod) before the next test starts, so a flood never leaks into it.
struct Background(Option<std::thread::JoinHandle<Result<String>>>);

impl Background {
    fn spawn(spec: ProbeSpec, script: String, t: String, bound: u32) -> Background {
        Background(Some(std::thread::spawn(move || {
            run(&spec, &script, &t, bound)
        })))
    }

    /// The script's output once it has ended.
    fn finish(mut self) -> Result<String> {
        self.0
            .take()
            .map(|h| {
                h.join()
                    .map_err(|_| anyhow::anyhow!("the background script panicked"))?
            })
            .unwrap_or_else(|| Ok(String::new()))
    }
}

impl Drop for Background {
    fn drop(&mut self) {
        if let Some(h) = self.0.take() {
            let _ = h.join();
        }
    }
}

/// A raw request head to the broker's reverse route of the credentialed entry, `\r\n` ended, with the token from `$T`.
fn head(method: &str, path: &str, extra: &str) -> String {
    format!(
        "{method} /{ENTRY}{path} HTTP/1.1\\r\\nHost: b\\r\\nx-kubeclaw-token: '\"$T\"'\\r\\n{extra}"
    )
}

/// `nc` with an outer bound, reading the response into `out`.
fn nc(out: &str) -> String {
    format!("timeout 100 nc {} 8443 > {out} 2>&1", broker_host())
}

/// One curl status through the broker's reverse route.
fn curl_status(path: &str, extra: &str) -> String {
    format!(
        "curl -s -o /dev/null --max-time 20 -w 'STATUS=%{{http_code}}\\n' -H \"x-kubeclaw-token: $T\" {extra} '{}/{ENTRY}{path}'",
        broker_url()
    )
}

// ---------- both planes ----------

#[test]
fn a_slow_header_client_is_cut_at_ten_seconds() -> Result<()> {
    let _g = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    if !on_plane(None)? {
        return Ok(());
    }
    let w = Watch::start()?;
    let t = token("res-slowhead", &[ENTRY])?;
    // A partial head (no blank line), then silence: the broker (or Envoy) must close the connection by itself.
    let script = format!(
        "rm -f /tmp/o; : > /tmp/o; S=$(date +%s); ( ( printf '{}'; sleep 40 ) | timeout 40 nc {} 8443 > /tmp/o 2>&1 ) > /dev/null 2>&1 & i=0; while [ ! -s /tmp/o ] && [ $i -lt 45 ]; do sleep 1; i=$((i+1)); done; echo ELAPSED=$(( $(date +%s) - S )); head -c 200 /tmp/o | head -1; true",
        head("GET", "/get", ""),
        broker_host()
    );
    let out = run(&attacker(), &script, &t, 70)?;
    let elapsed = num(&out, "ELAPSED")?;
    ensure!(
        (9..=16).contains(&elapsed),
        "a partial head was cut after {elapsed} s, want 10 s to 15 s: {out}"
    );
    w.finish()
}

#[test]
fn a_long_connect_tunnel_is_not_cut() -> Result<()> {
    let _g = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    if !on_plane(None)? || !fixtures()? {
        return Ok(());
    }
    let w = Watch::start()?;
    let t = token("res-tunnel", &[PUBLIC_ENTRY])?;
    // One curl, 65 requests of about a second each over one keep-alive connection: one CONNECT, then the tunnel stays open for over 60 s.
    let script = format!(
        "URLS=''; i=0; while [ $i -lt 65 ]; do URLS=\"$URLS https://{TUNNEL_HOST}/delay/1\"; i=$((i+1)); done; \
         curl -s -o /dev/null --max-time 130 --cacert /ca/ca.pem -x \"http://k:$T@{}:8443\" -w 'R %{{http_code}}\\n' $URLS",
        broker_host()
    );
    let start = Instant::now();
    let out = run(&attacker(), &script, &t, 150)?;
    let ok = out.lines().filter(|l| l.trim() == "R 200").count();
    ensure!(
        start.elapsed() > Duration::from_secs(60) && ok >= 63,
        "the tunnel carried {ok} of 65 requests in {:?}: {out}",
        start.elapsed()
    );
    w.finish()
}

#[test]
fn a_slow_upstream_response_is_not_cut() -> Result<()> {
    let _g = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    if !on_plane(None)? {
        return Ok(());
    }
    let w = Watch::start()?;
    let t = token("res-slow", &[ENTRY])?;
    // The upstream waits 10 s, then drips for 10 s: the first byte arrives after 10 s and the response ends after 20 s.
    let script = format!(
        "curl -s -o /dev/null --max-time 60 -w 'STATUS=%{{http_code}}\\nTIME=%{{time_total}}\\nBYTES=%{{size_download}}\\n' -H \"x-kubeclaw-token: $T\" '{}/{ENTRY}/drip?delay=10&duration=10&numbytes=10'",
        broker_url()
    );
    let out = run(&attacker(), &script, &t, 80)?;
    ensure!(
        field(&out, "STATUS") == Some("200"),
        "the slow response was not served: {out}"
    );
    ensure!(
        num(&out, "BYTES")? == 10,
        "the slow response was cut short: {out}"
    );
    let secs: f64 = field(&out, "TIME")
        .and_then(|v| v.parse().ok())
        .context("no TIME")?;
    ensure!(
        secs >= 19.0,
        "the upstream answered in {secs} s, the test did not exercise a slow response: {out}"
    );
    w.finish()
}

#[test]
fn a_streamed_response_is_not_cut() -> Result<()> {
    let _g = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    if !on_plane(None)? {
        return Ok(());
    }
    let w = Watch::start()?;
    let t = token("res-stream", &[ENTRY])?;
    // Seven responses of 9 bytes, one per second, over one keep-alive connection: 63 s on one connection, each streamed.
    let one = format!(
        "'{}/{ENTRY}/drip?duration=9&numbytes=9&delay=0'",
        broker_url()
    );
    let urls = vec![one; 7].join(" ");
    let script = format!(
        "curl -s -o /dev/null --max-time 120 -w '\\nR %{{http_code}} %{{size_download}}\\n' -H \"x-kubeclaw-token: $T\" {urls}"
    );
    let start = Instant::now();
    let out = run(&attacker(), &script, &t, 140)?;
    let ok = out.lines().filter(|l| l.trim() == "R 200 9").count();
    ensure!(
        ok == 7 && start.elapsed() > Duration::from_secs(60),
        "{ok} of 7 streamed responses completed in {:?}: {out}",
        start.elapsed()
    );
    w.finish()
}

#[test]
fn a_single_response_over_sixty_seconds_is_not_cut() -> Result<()> {
    let _g = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    if !on_plane(None)? {
        return Ok(());
    }
    let w = Watch::start()?;
    let t = token("res-long", &[ENTRY])?;
    // One response that takes 65 s to complete (go-httpbin runs with `-max-duration 90s`): a 30 s or 45 s per-response timeout would cut it.
    let script = format!(
        "curl -s -o /dev/null --max-time 100 -w 'STATUS=%{{http_code}}\\nTIME=%{{time_total}}\\nBYTES=%{{size_download}}\\n' -H \"x-kubeclaw-token: $T\" '{}/{ENTRY}/drip?delay=0&duration=65&numbytes=65'",
        broker_url()
    );
    let out = run(&attacker(), &script, &t, 120)?;
    ensure!(
        field(&out, "STATUS") == Some("200") && num(&out, "BYTES")? == 65,
        "the 65 s response was cut or refused: {out}"
    );
    let secs: f64 = field(&out, "TIME")
        .and_then(|v| v.parse().ok())
        .context("no TIME")?;
    ensure!(
        secs >= 64.0,
        "the upstream answered in {secs} s, the test did not exercise a response over 60 s: {out}"
    );
    w.finish()
}

#[test]
fn a_second_pods_call_still_succeeds_during_slow_connections() -> Result<()> {
    let _g = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    if !on_plane(None)? {
        return Ok(());
    }
    let w = Watch::start()?;
    let unavailable_before = coordinator_logs_all()?
        .matches("registry_unavailable")
        .count();
    let attacker_token = token("res-attacker", &[ENTRY])?;
    let control_token = token("res-control", &[ENTRY])?;
    // One pod holds 150 partial heads for 8 s (three batches) and, in the background, four 8 MiB uploads stalled after a byte (its whole body share on
    // the Rust plane; a held request on the Envoy plane) for 25 s.
    let upload = |n: u32| {
        format!(
            "( ( printf '{}'; printf x; sleep 25 ) | timeout 40 nc {} 8443 >/tmp/up{n} 2>&1 & );",
            head(
                "POST",
                "/post",
                "Content-Length: 8388608\\r\\nContent-Type: application/octet-stream\\r\\n\\r\\n"
            ),
            broker_host()
        )
    };
    let uploads: String = (1..=4).map(upload).collect();
    let batch = format!(
        "i=0; while [ $i -lt 150 ]; do ( ( printf '{}'; sleep 8 ) | timeout 12 nc {} 8443 >/dev/null 2>&1 & ); i=$((i+1)); done; sleep 9;",
        head("GET", "/get", ""),
        broker_host()
    );
    let script = format!("{uploads} {batch} {batch} {batch} echo DONE=1");
    let flood = Background::spawn(attacker(), script, attacker_token, 90);
    std::thread::sleep(Duration::from_secs(3));
    // The second pod's calls: a GET and a POST in turn, each a request the broker decides, relays and reports to the coordinator.
    let mut served = 0;
    for i in 0..10 {
        let (path, extra) = if i % 2 == 0 {
            ("/get", "")
        } else {
            ("/post", "--data 'hello'")
        };
        let out = run(&control(), &curl_status(path, extra), &control_token, 40)?;
        ensure!(
            field(&out, "STATUS") == Some("200"),
            "the second pod's call to {path} was refused during the flood: {out}"
        );
        served += 1;
        std::thread::sleep(Duration::from_secs(1));
    }
    let out = flood.finish()?;
    ensure!(
        field(&out, "DONE") == Some("1"),
        "the flood script did not finish: {out}"
    );
    ensure!(served == 10, "only {served} control calls were served");
    let unavailable_after = coordinator_logs_all()?
        .matches("registry_unavailable")
        .count();
    ensure!(
        unavailable_after == unavailable_before,
        "the coordinator logged registry_unavailable {} times during the flood",
        unavailable_after - unavailable_before
    );
    w.finish()
}

// ---------- Rust plane only ----------

#[test]
fn a_stalled_upload_returns_its_budget() -> Result<()> {
    let _g = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    if !on_plane(Some(false))? {
        return Ok(());
    }
    let w = Watch::start()?;
    let t = token("res-stall", &[ENTRY])?;
    // A body one byte short of its declared length, then silence: the broker answers 408 at its 60 s body deadline.
    let script = format!(
        "rm -f /tmp/o; : > /tmp/o; S=$(date +%s); ( ( printf '{}'; head -c 999 /dev/zero; sleep 85 ) | {} ) > /dev/null 2>&1 & i=0; while [ ! -s /tmp/o ] && [ $i -lt 100 ]; do sleep 1; i=$((i+1)); done; echo ELAPSED=$(( $(date +%s) - S )); head -1 /tmp/o; true",
        head("POST", "/post", "Content-Length: 1000\\r\\nContent-Type: application/octet-stream\\r\\n\\r\\n"),
        nc("/tmp/o")
    );
    let out = run(&attacker(), &script, &t, 120)?;
    let elapsed = num(&out, "ELAPSED")?;
    ensure!(
        out.contains(" 408 "),
        "the stalled upload was not answered 408: {out}"
    );
    ensure!(
        (55..=75).contains(&elapsed),
        "the stalled upload ended after {elapsed} s, want about 60 s: {out}"
    );
    // The budget is back: a normal upload is served.
    let out = run(&attacker(), &curl_status("/post", "--data 'hello'"), &t, 40)?;
    ensure!(
        field(&out, "STATUS") == Some("200"),
        "a normal upload after the stalled one was refused: {out}"
    );
    w.finish()
}

#[test]
fn one_token_cannot_exhaust_the_budget_for_another() -> Result<()> {
    let _g = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    if !on_plane(Some(false))? {
        return Ok(());
    }
    let w = Watch::start()?;
    let t = token("res-share-a", &[ENTRY])?;
    let other = token("res-share-b", &[ENTRY])?;
    // Five 8 MiB bodies on one token, each stalled after one byte: the share is 32 MiB, so the fifth is refused 503 with Retry-After.
    let stalled = |n: u32| {
        format!(
            "( ( printf '{}'; printf x; sleep 25 ) | {} ) &",
            head(
                "POST",
                "/post",
                "Content-Length: 8388608\\r\\nContent-Type: application/octet-stream\\r\\n\\r\\n"
            ),
            nc(&format!("/tmp/o{n}"))
        )
    };
    let mut script = String::new();
    for n in 1..=5 {
        script.push_str(&stalled(n));
        script.push_str(" sleep 1; ");
    }
    // The second token is served while the first holds its whole share.
    script.push_str(&format!(
        "OTHER=$(curl -s -o /dev/null --max-time 20 -w '%{{http_code}}' -H \"x-kubeclaw-token: $TOTHER\" --data 'hi' '{}/{ENTRY}/post'); echo OTHER=$OTHER; sleep 2; ",
        broker_url()
    ));
    script.push_str("for n in 1 2 3 4 5; do echo \"FIRST$n=$(head -1 /tmp/o$n)\"; done; echo \"RETRY=$(grep -il '^retry-after' /tmp/o5 | head -1)\"; wait; true");
    let out = probe_exec_bounded(&attacker(), &script, &[("T", &t), ("TOTHER", &other)], 80)?;
    ensure!(
        field(&out, "OTHER") == Some("200"),
        "the second token was not served while the first held its share: {out}"
    );
    for n in 1..=4 {
        ensure!(
            !field(&out, &format!("FIRST{n}"))
                .unwrap_or("")
                .contains(" 503 "),
            "stalled body {n} was refused although the share holds four: {out}"
        );
    }
    ensure!(
        field(&out, "FIRST5").unwrap_or("").contains(" 503 "),
        "the fifth 8 MiB body on one token was not refused 503: {out}"
    );
    ensure!(
        field(&out, "RETRY").is_some_and(|v| !v.is_empty()),
        "the 503 carried no Retry-After: {out}"
    );
    w.finish()
}

#[test]
fn a_trickled_body_is_cut_at_the_floor() -> Result<()> {
    let _g = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    if !on_plane(Some(false))? {
        return Ok(());
    }
    let w = Watch::start()?;
    let t = token("res-trickle", &[ENTRY])?;
    // One byte a second against a declared megabyte: far under 64 KiB/s and unable to finish, so the broker cuts it after the grace period.
    let script = format!(
        "S=$(date +%s); ( printf '{}'; i=0; while [ $i -lt 45 ]; do printf x; sleep 1; i=$((i+1)); done ) | {{ {}; echo ELAPSED=$(( $(date +%s) - S )); }}; head -1 /tmp/o; true",
        head("POST", "/post", "Content-Length: 1000000\\r\\nContent-Type: application/octet-stream\\r\\n\\r\\n"),
        nc("/tmp/o")
    );
    let out = run(&attacker(), &script, &t, 90)?;
    let elapsed = num(&out, "ELAPSED")?;
    ensure!(
        elapsed < 30,
        "a trickled body was held for {elapsed} s: {out}"
    );
    ensure!(
        !out.contains("HTTP/1.1 2"),
        "a trickled body was answered with a success status: {out}"
    );
    w.finish()
}

#[test]
fn the_probes_answer_while_many_connections_are_held() -> Result<()> {
    let _g = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    if !on_plane(Some(false))? {
        return Ok(());
    }
    let with_tunnel = fixtures()?;
    let w = Watch::start()?;
    let t = token("res-cap", &[ENTRY, PUBLIC_ENTRY])?;
    let control_token = token("res-cap-control", &[ENTRY])?;
    ensure!(
        healthz()? == "ok",
        "the health listener did not answer before the test"
    );
    // A tunnel opened first (about 25 s of requests), then a batch of 600 partial-head connections from this one pod every 4 s, five times. The
    // broker closes each connection at 10 s, so connections are held from the first batch to the last, and 600 is over the 512 a peer address may
    // hold: the surplus is closed at once and the pod holds at most 512 at a time.
    let tunnel = if with_tunnel {
        format!(
            "( curl -s -o /dev/null --max-time 60 --cacert /ca/ca.pem -x \"http://k:$T@{}:8443\" -w 'R %{{http_code}}\\n' $(for i in $(seq 1 25); do echo https://{TUNNEL_HOST}/delay/1; done) > /tmp/tunnel 2>&1 & ); sleep 3;",
            broker_host()
        )
    } else {
        String::new()
    };
    let batch = format!(
        "i=0; while [ $i -lt 600 ]; do ( ( printf '{}'; sleep 12 ) | timeout 14 nc {} 8443 >/dev/null 2>&1 & ); i=$((i+1)); done; sleep 4;",
        head("GET", "/get", ""),
        broker_host()
    );
    let script = format!(
        "{tunnel} {batch} {batch} {batch} {batch} {batch} sleep 12; echo TUNNEL_OK=$(grep -c '^R 200' /tmp/tunnel 2>/dev/null); echo DONE=1"
    );
    let hold = Background::spawn(attacker(), script, t, 120);
    // Sampled inside the first batches (the script starts holding at once; the tunnel setup adds 3 s).
    std::thread::sleep(Duration::from_secs(5));
    for _ in 0..5 {
        ensure!(
            healthz()? == "ok",
            "the health listener did not answer while connections were held"
        );
        ensure!(
            broker_ready()?,
            "the broker pod went NotReady while connections were held"
        );
        let out = run(&control(), &curl_status("/get", ""), &control_token, 40)?;
        ensure!(
            field(&out, "STATUS") == Some("200"),
            "a second pod's call was refused while one pod held its connections: {out}"
        );
        std::thread::sleep(Duration::from_secs(2));
    }
    let out = hold.finish()?;
    ensure!(
        field(&out, "DONE") == Some("1"),
        "the hold script did not finish: {out}"
    );
    if with_tunnel {
        ensure!(
            num(&out, "TUNNEL_OK")? >= 20,
            "the tunnel opened before the connections stopped carrying bytes: {out}"
        );
    }
    w.finish()
}

#[test]
fn the_pooled_client_idle_then_post_is_not_reset() -> Result<()> {
    let _g = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    if !on_plane(Some(false))? {
        return Ok(());
    }
    let w = Watch::start()?;
    let t = token("res-pooled", &[ENTRY])?;
    // One connection: a GET, 15 s idle (past the 10 s header deadline, inside the 60 s keep-alive idle), then a POST with a body.
    let script = format!(
        "( printf '{}'; sleep 15; printf '{}hello'; sleep 3 ) | timeout 40 nc {} 8443 > /tmp/o 2>&1; echo OK200=$(grep -c '^HTTP/1.1 200' /tmp/o); true",
        head("GET", "/get", "\\r\\n"),
        head("POST", "/post", "Content-Length: 5\\r\\nContent-Type: text/plain\\r\\n\\r\\n"),
        broker_host()
    );
    let out = run(&attacker(), &script, &t, 70)?;
    ensure!(
        num(&out, "OK200")? == 2,
        "the POST after an idle pooled connection was reset: {out}"
    );
    w.finish()
}

fn broker_container(pod: &Value, name: &str) -> Value {
    pod["spec"]["containers"]
        .as_array()
        .and_then(|cs| cs.iter().find(|c| c["name"] == name))
        .cloned()
        .unwrap_or(Value::Null)
}

fn assert_broker_figures(pod: &Value) -> Result<()> {
    let r = &broker_container(pod, "broker")["resources"];
    ensure!(
        r["requests"]["memory"] == "256Mi",
        "broker memory request: {r}"
    );
    ensure!(r["requests"]["cpu"] == "100m", "broker cpu request: {r}");
    ensure!(r["limits"]["memory"] == "1Gi", "broker memory limit: {r}");
    ensure!(
        r["limits"]["cpu"].is_null(),
        "the broker has a cpu limit: {r}"
    );
    Ok(())
}

#[test]
fn the_broker_pod_has_requests_and_limits() -> Result<()> {
    let _g = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    if !on_plane(Some(false))? {
        return Ok(());
    }
    let w = Watch::start()?;
    let pod = broker_pod_json()?;
    assert_broker_figures(&pod)?;
    ensure!(
        pod["status"]["qosClass"] == "Burstable",
        "the broker pod's qosClass is {}",
        pod["status"]["qosClass"]
    );
    let dep: Value = serde_json::from_str(&kubectl(&[
        "-n",
        NAMESPACE,
        "get",
        "deployment",
        "broker",
        "-o",
        "json",
    ])?)?;
    let r = &dep["spec"]["template"]["spec"]["containers"][0]["resources"];
    ensure!(
        r["limits"]["memory"] == "1Gi" && r["requests"]["memory"] == "256Mi",
        "the Deployment's resources: {r}"
    );
    w.finish()
}

#[test]
fn healthz_answers_on_the_health_port() -> Result<()> {
    let _g = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    if !on_plane(Some(false))? {
        return Ok(());
    }
    let w = Watch::start()?;
    ensure!(healthz()? == "ok", "GET /healthz on 9008 did not answer ok");
    let pod = broker_pod_json()?;
    let c = broker_container(&pod, "broker");
    for probe in ["readinessProbe", "livenessProbe"] {
        ensure!(
            c[probe]["httpGet"]["port"] == 9008,
            "the {probe} does not target 9008: {}",
            c[probe]
        );
    }
    w.finish()
}

// ---------- Envoy plane only ----------

#[test]
fn the_broker_container_keeps_its_figures_in_envoy_mode() -> Result<()> {
    let _g = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    if !on_plane(Some(true))? {
        return Ok(());
    }
    let w = Watch::start()?;
    let pod = broker_pod_json()?;
    assert_broker_figures(&pod)?;
    let e = &broker_container(&pod, "envoy")["resources"];
    ensure!(
        e["requests"]["memory"] == "1536Mi" && e["limits"]["memory"] == "1536Mi",
        "the Envoy container's resources: {e}"
    );
    w.finish()
}

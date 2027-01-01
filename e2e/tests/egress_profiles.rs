// e2e/tests/egress_profiles.rs
//
// Operator egress profiles (docs/specs/2026-10-26-v2-egress-profiles.md section 6). `direct_get` (bound to e2e-direct)
// reaches the plain-HTTP host fixture 192.168.58.10:18080 directly, with no proxy, and resolves the one-label Service
// name `echo-upstream` through cluster DNS; `plain_get` (the same image, bound to nothing) does neither; `mismatch_get`
// (registered with an image other than its binding) fails with the P9 message and never creates a Job. Runtime NET_RAW
// and ping are NOT exercised here: the unit tests pin their Job spec. Run with `-- --test-threads=1`.
mod support;

use std::process::{Child, Stdio};
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use support::*;

const CHANNEL: &str = "egress-http";
const USER: &str = "egress-user";
const NATIVE_USER: &str = "e2e-user";
const IMAGE: &str = "tool-http-get:e2e";
const BOUND: &str = "direct_get";
const TWIN: &str = "plain_get";
const MISMATCH: &str = "mismatch_get";
/// The plain-HTTP go-httpbin on the docker bridge (range-target-ext). Only e2e-direct-egress lets a tool Job reach it.
const FIXTURE_URL: &str = "http://192.168.58.10:18080/get";
/// A ONE-LABEL Service name: it resolves only through the pod resolver's search path (ClusterFirst), never through
/// restricted-dns, which has no search domains. (A fully-qualified name would resolve under both: it proves nothing.)
const SHORT_NAME_URL: &str = "http://echo-upstream:8080/get";
const P9_MESSAGE: &str = "tool 'mismatch_get' is bound to egress profile 'e2e-mismatch' but its registered image \
                          differs from the operator's binding";

struct TempFile(std::path::PathBuf);
impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

struct Watch(Child);
impl Drop for Watch {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Foreground Jobs are deleted ~0.5 s after the call returns, so capture them while they exist.
fn watch_jobs_of(tool: &str, path: &std::path::Path) -> Result<Watch> {
    let out = std::fs::File::create(path)?;
    let child = kubectl_cmd()
        .args(["-n", NAMESPACE, "get", "jobs", "-l", &format!("kubeclaw.io/tool={tool}"), "-o", "json", "--watch"])
        .stdout(Stdio::from(out))
        .stderr(Stdio::null())
        .spawn()
        .context("starting kubectl get jobs --watch")?;
    Ok(Watch(child))
}

/// Every pod template (`spec.template`) in the captured stream of concatenated Job / List documents.
fn pod_templates(captured: &str) -> Vec<Value> {
    fn walk(v: &Value, out: &mut Vec<Value>) {
        match v {
            Value::Object(m) => {
                if let Some(t) = m.get("template").filter(|t| t["spec"]["containers"].is_array()) {
                    out.push(t.clone());
                }
                m.values().for_each(|c| walk(c, out));
            }
            Value::Array(a) => a.iter().for_each(|c| walk(c, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    for doc in serde_json::Deserializer::from_str(captured).into_iter::<Value>().flatten() {
        walk(&doc, &mut out);
    }
    out
}

struct World {
    adapter: ChannelHttpProcess,
    _pf: PortForward,
    _credential: TempFile,
}

/// Registers the three tools (all with the non-connect `echo-passthrough` credential, so NO HTTPS_PROXY is injected),
/// starts the http channel adapter against the coordinator.
fn world() -> Result<World> {
    let _ring = shared_ring();
    let credential = seed_e2e_fixture(
        CHANNEL,
        USER,
        &[BOUND, TWIN, MISMATCH],
        &[
            (BOUND, IMAGE, "echo-passthrough"),
            (TWIN, IMAGE, "echo-passthrough"),
            (MISMATCH, IMAGE, "echo-passthrough"),
        ],
    )?;
    // The seed's upsert keeps a stale `image` from an earlier run; this file's tools must carry exactly IMAGE.
    psql_scalar(&format!(
        "UPDATE tool_manifest SET image = '{IMAGE}' WHERE name IN ('{BOUND}', '{TWIN}', '{MISMATCH}')"
    ))?;
    let credential_file = write_temp_credential("egress-profiles", &credential);
    let guard = TempFile(credential_file.clone());
    let binary = channel_http_binary()?;
    let pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start(
        &binary,
        &format!("http://127.0.0.1:{}", pf.local_port),
        CHANNEL,
        &credential_file,
    )?;
    Ok(World { adapter, _pf: pf, _credential: guard })
}

impl World {
    fn call(&self, tool: &str, url: &str) -> Result<String> {
        let args = json!({ "url": url });
        self.adapter.say(
            NATIVE_USER,
            &unique("eg-conv"),
            &format!("CALL_TOOL:{tool}:{args}"),
            &unique("eg-key"),
        )
    }
}

fn watch_path(label: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("egress-profiles-{label}-{}.json", std::process::id()))
}

#[test]
fn a_profiled_tool_reaches_the_fixture_directly_and_resolves_a_short_name_through_cluster_dns() -> Result<()> {
    ensure_control_plane()?;
    let w = world()?;
    let file = watch_path("bound");
    let _file_guard = TempFile(file.clone());
    let _watch = watch_jobs_of(BOUND, &file)?;
    std::thread::sleep(Duration::from_secs(2)); // let the watch establish before the Job exists

    // (1) Direct TCP to the host fixture: no proxy, no broker, the operator's NetworkPolicy is the only path.
    let text = w.call(BOUND, FIXTURE_URL)?;
    ensure!(
        text.contains("\"url\"") && text.contains("192.168.58.10:18080") && !text.contains("request failed"),
        "the profiled tool did not reach the fixture: {text}"
    );
    // (2) The one-label name resolves only through ClusterFirst's search path, then reaches echo-upstream directly.
    let text = w.call(BOUND, SHORT_NAME_URL)?;
    ensure!(
        text.contains("\"url\"") && text.contains("echo-upstream:8080") && !text.contains("request failed"),
        "the profiled tool could not resolve the short name through cluster DNS: {text}"
    );

    // The Job objects that served both calls: the label, ClusterFirst with no dnsConfig, and no proxy injection.
    std::thread::sleep(Duration::from_secs(1));
    let captured = std::fs::read_to_string(&file).context("reading the captured Job objects")?;
    let templates = pod_templates(&captured);
    ensure!(!templates.is_empty(), "no Job captured for {BOUND}: {captured}");
    for t in &templates {
        let labels = &t["metadata"]["labels"];
        ensure!(labels["kubeclaw.io/egress-profile"] == "e2e-direct", "missing the profile label: {labels}");
        ensure!(labels["kubeclaw.io/workload"] == "true", "the T3 workload label must remain: {labels}");
        ensure!(t["spec"]["dnsPolicy"] == "ClusterFirst", "dnsPolicy: {}", t["spec"]["dnsPolicy"]);
        ensure!(t["spec"].get("dnsConfig").is_none(), "ClusterFirst must carry no dnsConfig");
        let sc = &t["spec"]["containers"][0]["securityContext"];
        ensure!(sc["allowPrivilegeEscalation"] == false, "escalation must stay off without NET_RAW: {sc}");
        let env = t["spec"]["containers"][0]["env"].to_string();
        ensure!(!env.contains("HTTPS_PROXY"), "the direct path must not use the proxy: {env}");
    }
    // The per-spawn log line (P11) and the startup summary and digest WARN (P8, P11).
    wait_for_log_line(
        "coordinator",
        &format!("egress_profile=e2e-direct tool={BOUND} image={IMAGE} job="),
        Duration::from_secs(20),
    )?;
    Ok(())
}

#[test]
fn the_unprofiled_twin_of_the_same_image_is_blocked_and_cannot_resolve_the_short_name() -> Result<()> {
    ensure_control_plane()?;
    let w = world()?;
    let file = watch_path("twin");
    let _file_guard = TempFile(file.clone());
    let _watch = watch_jobs_of(TWIN, &file)?;
    std::thread::sleep(Duration::from_secs(2));

    // Positive control: the profiled tool reaches the same URLs right now, so the failures below are the profile's
    // absence and nothing else (the fixture is up, the cluster policy is in place).
    let control = w.call(BOUND, FIXTURE_URL)?;
    ensure!(control.contains("\"url\"") && !control.contains("request failed"), "control failed: {control}");

    // The twin cannot resolve the short name: restricted-dns has no search domains, so this is a resolver error.
    let dns = w.call(TWIN, SHORT_NAME_URL)?;
    ensure!(!dns.contains("\"headers\""), "the twin reached echo-upstream: {dns}");
    ensure!(
        dns.contains("request failed") && (dns.contains("dns error") || dns.contains("failed to lookup")),
        "expected the vehicle's resolver failure for the twin (proves it is registered and ran), got: {dns}"
    );
    // The twin cannot reach the fixture: the default policy drops the connection (a timeout), it never answers.
    let blocked = w.call(TWIN, FIXTURE_URL)?;
    ensure!(!blocked.contains("\"headers\""), "the twin reached the fixture: {blocked}");
    // The "blocked" claim needs the SPECIFIC transport failure, not any failure (an unknown tool, a grant error or a
    // Job-deadline kill would also lack "headers"). `tool-http-get` prints `request failed: <reqwest error chain>`
    // (reference/tool-http-get/src/main.rs `fetch`), and a dropped SYN surfaces as reqwest's timeout text
    // (`operation timed out`, the vehicle's own 30 s client timeout) or, for a reset, `client error (Connect)` or
    // `Connection refused`. The DNS half above already proved the twin is registered and runs (it returned the
    // vehicle's own `request failed ... dns error`), and the control above proved the fixture is reachable.
    ensure!(blocked.contains("request failed"), "the twin did not fail in the vehicle's request: {blocked}");
    ensure!(
        blocked.contains("timed out") || blocked.contains("client error (Connect)") || blocked.contains("refused"),
        "expected a connect timeout or refusal for the twin, got: {blocked}"
    );
    ensure!(
        !blocked.contains("dns error"),
        "the fixture is an IP; a resolver error means the wrong failure: {blocked}"
    );

    // The twin's Job carries neither the label nor ClusterFirst: it is exactly today's posture.
    std::thread::sleep(Duration::from_secs(1));
    let captured = std::fs::read_to_string(&file).context("reading the captured Job objects")?;
    let templates = pod_templates(&captured);
    ensure!(!templates.is_empty(), "no Job captured for {TWIN}: {captured}");
    for t in &templates {
        ensure!(
            t["metadata"]["labels"].get("kubeclaw.io/egress-profile").is_none(),
            "the unprofiled twin carries the profile label: {}",
            t["metadata"]["labels"]
        );
        ensure!(t["spec"]["dnsPolicy"] == "None", "the twin's dnsPolicy: {}", t["spec"]["dnsPolicy"]);
        ensure!(
            t["spec"]["dnsConfig"]["nameservers"] == json!(["10.96.0.53"]),
            "the twin lost the restricted resolver: {}",
            t["spec"]["dnsConfig"]
        );
    }
    Ok(())
}

#[test]
fn an_image_mismatched_tool_call_fails_with_the_p9_message_and_creates_no_job() -> Result<()> {
    ensure_control_plane()?;
    let w = world()?;
    let jobs_of = |tool: &str| -> Result<usize> {
        Ok(kubectl(&["-n", NAMESPACE, "get", "jobs", "-l", &format!("kubeclaw.io/tool={tool}"), "-o", "name"])?
            .lines()
            .filter(|l| !l.trim().is_empty())
            .count())
    };
    let before = jobs_of(MISMATCH)?;
    let text = w.call(MISMATCH, FIXTURE_URL)?;
    ensure!(text.contains(P9_MESSAGE), "expected the P9 message, got: {text}");
    ensure!(!text.contains("\"headers\""), "the mismatched tool ran: {text}");
    wait_for_log_line("coordinator", "egress profile image mismatch: tool call refused", Duration::from_secs(20))?;
    std::thread::sleep(Duration::from_secs(2)); // a late Job would show by now
    ensure!(jobs_of(MISMATCH)? == before, "a Job was created for the mismatched tool");
    Ok(())
}

#[test]
fn startup_logs_the_profiles_and_warns_about_unpinned_images() -> Result<()> {
    ensure_control_plane()?;
    wait_for_log_line(
        "coordinator",
        "egress profile name=e2e-direct tools=[direct_get=tool-http-get:e2e] dns=cluster capabilities=[] ping=false \
         requires_approval=false",
        Duration::from_secs(20),
    )?;
    wait_for_log_line(
        "coordinator",
        "egress profile 'e2e-direct' binds tool 'direct_get' to image 'tool-http-get:e2e' which is not digest-pinned",
        Duration::from_secs(5),
    )?;
    wait_for_log_line("coordinator", "a mutable tag can be repointed", Duration::from_secs(5))
}

/// Non-cluster pin: the manifests bind exactly the tools the tests register, the policy selects the label the profile
/// puts on pods, and the coordinator overlay carries the variable and the mount.
#[test]
fn manifests_pin_the_bindings_the_policy_selector_and_the_coordinator_wiring() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let text = std::fs::read_to_string(root.join("manifests/egress-profiles.yaml")).unwrap();
    let docs: Vec<Value> = serde_yaml::Deserializer::from_str(&text)
        .map(|d| serde::Deserialize::deserialize(d).expect("valid YAML document"))
        .collect();
    let cm = docs.iter().find(|d| d["kind"] == "ConfigMap").expect("the profiles ConfigMap");
    assert_eq!(cm["metadata"]["name"], "kubeclaw-egress-profiles");
    let file: Value = serde_json::from_str(cm["data"]["profiles.json"].as_str().unwrap()).unwrap();
    let profiles = file["profiles"].as_array().unwrap();
    let find = |n: &str| profiles.iter().find(|p| p["name"] == n).unwrap_or_else(|| panic!("profile {n}"));
    assert_eq!(find("e2e-direct")["tools"], json!([{"name": BOUND, "image": IMAGE}]));
    assert_eq!(find("e2e-direct")["dns"], "cluster");
    assert_eq!(find("e2e-mismatch")["tools"][0]["name"], MISMATCH);
    assert_ne!(find("e2e-mismatch")["tools"][0]["image"], IMAGE, "the mismatch profile must bind a different image");
    assert!(
        !profiles.iter().any(|p| p["tools"].as_array().unwrap().iter().any(|t| t["name"] == TWIN)),
        "the twin must stay unbound"
    );
    let np = docs.iter().find(|d| d["kind"] == "NetworkPolicy").expect("the operator NetworkPolicy");
    assert_eq!(np["spec"]["podSelector"]["matchLabels"]["kubeclaw.io/egress-profile"], "e2e-direct");
    let ports: Vec<i64> = np["spec"]["egress"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|r| r["ports"].as_array().unwrap().iter().filter_map(|p| p["port"].as_i64()))
        .collect();
    assert!(ports.contains(&18080) && ports.contains(&8080) && ports.contains(&53), "{ports:?}");
    let kust = std::fs::read_to_string(root.join("manifests/kustomization.yaml")).unwrap();
    for needle in [
        "- egress-profiles.yaml",
        "name: KUBECLAW_EGRESS_PROFILES_PATH",
        "value: /etc/kubeclaw/egress-profiles/profiles.json",
        "name: kubeclaw-egress-profiles",
    ] {
        assert!(kust.contains(needle), "kustomization.yaml lost: {needle}");
    }
    // The file is reloaded on change: the ConfigMap must be mounted as a directory. A `subPath` mount never updates.
    let patch_start = kust.find("name: KUBECLAW_EGRESS_PROFILES_PATH").unwrap();
    let patch = &kust[patch_start..];
    let patch = &patch[..patch.find("name: kubeclaw-egress-profiles").unwrap()];
    assert!(patch.contains("mountPath: /etc/kubeclaw/egress-profiles\n"), "the profiles directory is mounted: {patch}");
    assert!(!patch.contains("subPath"), "a subPath mount never sees a ConfigMap update: {patch}");
}

// e2e/tests/https_proxy.rs
//
// HTTPS_PROXY / CONNECT to public entries (docs/specs/2026-10-25-v2-https-proxy.md section 7). (1) A stock `curlimages/curl`
// probe Job with `HTTPS_PROXY=http://k:<token>@broker:8443` against the `public-probe` / `public-open` entries and the
// go-httpbin fixture behind the fake `acme.test` zone (same cluster and fixtures as public_egress.rs; CA from the
// `dynamic-ca` Secret). (2) A coordinator-launched tool Job (`tool-http-get:e2e` with the `url` / `ca_pem` arguments) whose
// Job object must hold a secretKeyRef and no token text. Run with `-- --test-threads=1`.
mod support;

use std::io::{Read, Write};
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

use anyhow::{ensure, Context, Result};
use serde_json::json;
use support::*;

const PROBE_ENTRY: &str = "public-probe";
const OPEN_ENTRY: &str = "public-open";
const PORT: u16 = 8443;
const TOOL: &str = "proxy_get";
const CHANNEL: &str = "proxy-http";
const USER: &str = "proxy-user";
/// A valid self-signed CA unrelated to the fixture's (generated once with openssl, key discarded).
const UNRELATED_CA_PEM: &str = r#"-----BEGIN CERTIFICATE-----
MIIDKTCCAhGgAwIBAgIUDxoQAUnFr5AGNkCq8bYYJoeR5lQwDQYJKoZIhvcNAQEL
BQAwJDEiMCAGA1UEAwwZS3ViZUNsYXcgZTJlIHVucmVsYXRlZCBDQTAeFw0yNjEw
MjYxMjIwMDRaFw0zNjEwMjMxMjIwMDRaMCQxIjAgBgNVBAMMGUt1YmVDbGF3IGUy
ZSB1bnJlbGF0ZWQgQ0EwggEiMA0GCSqGSIb3DQEBAQUAA4IBDwAwggEKAoIBAQDB
Ubx5+ROhPMsFgMAvjepLGciKqzEARRVwrY0hIUuDsj66qBQXAGUM2hzT4u8tpkvf
dqXyMclX1lVzZJrt67/bJFOyqsGBs8KTxHS+8hHHhyrVC8REJGNtegad9UKPF/We
6d+V0ruQDDchKq8FTNPcMpAjFDMgbkcH0B81WX4ed5fITjyzb0uWAxZM27QBUGeJ
hTI1Uju4XKjwy3o3ZuBRQYch2wD6Mlknp1405rRPTbLYY3jFiB4amChIviyVWrPS
c4R1leRndlitZSW/Mo6Rfgtjk2LNuXjLpxn+DkCMwrcQ3IwydLJRxDO2o58c0oL0
Dfo+te/OdG94NH+95kaTAgMBAAGjUzBRMB0GA1UdDgQWBBR38OKTnpqCv8QW77Cv
dRXNWuE/+zAfBgNVHSMEGDAWgBR38OKTnpqCv8QW77CvdRXNWuE/+zAPBgNVHRMB
Af8EBTADAQH/MA0GCSqGSIb3DQEBCwUAA4IBAQA9dbfiZBqrtqkX5NgYUinHHZpR
eIB7Uy4JOyhC7FmWCvqBZkv84xBwMpPhkMJIuT5HwxoCWIhdENJ8tosDIhVd/dIJ
bjuX3+XrIuOvQ5Ir1zVnprrGyEAyBSdJvxqgjtLPsM+rUU8CJ5MUATQeR9RKafP0
xVtZ7pLNN4LBqrOH/VEwpikiU+SYJflhIRMZJNcbHc01Q8voczxuXyXcvQnjUOcp
ma3whf4Gdv96Ep4dXnbVXMj+H1+CaYjMPRhseGSm9JV2bzfcRM8uo7nNnQAxbr9t
vIrU9DeSX99UkI/CegBBfC4pwI9HmMR4a//0R22ICgz7SlFqZE7nRjd2Mi7y
-----END CERTIFICATE-----
"#;
const NATIVE_USER: &str = "e2e-user";

fn principal(test: &str) -> String {
    format!("e2e-proxy-{test}-{}", std::process::id())
}

fn broker_authority() -> String {
    format!("broker.{NAMESPACE}.svc.cluster.local:8443")
}

struct JobGuard(String);
impl Drop for JobGuard {
    fn drop(&mut self) {
        let _ = kubectl_cmd().args(["delete", "job", &self.0, "-n", NAMESPACE, "--ignore-not-found", "--wait=false"]).output();
    }
}

struct Probe {
    status: String,
    connect: String,
    exit: String,
    body: String,
}

/// The raw script `sh -c` receives (one definition for the Job and the standing-pod exec; the proxy URL is an env var, not in the script).
fn probe_script(target: &str) -> String {
    format!(
        "curl -s -o /tmp/b -w 'STATUS=%{{http_code}}\nCONNECT=%{{http_connect}}\n' --max-time 20 --cacert /ca/ca.pem '{target}'; \
         echo EXIT=$?; echo 'BODY='; head -c 4000 /tmp/b; true"
    )
}

/// The standing probe pod's spec: the Job pod's labels, restricted DNS and read-only dynamic-ca mount at /ca.
fn probe_spec() -> support::ProbeSpec {
    support::ProbeSpec::curl(&[("kubeclaw.io/workload", "true")], true).with_secret_mount("dynamic-ca", "/ca")
}

fn probe_manifest(name: &str, proxy_url: &str, target: &str) -> String {
    let script = support::yaml_dq(&probe_script(target));
    format!(
        r#"apiVersion: batch/v1
kind: Job
metadata:
  name: {name}
  namespace: {NAMESPACE}
  labels:
    kubeclaw.io/workload: "true"
spec:
  backoffLimit: 0
  activeDeadlineSeconds: 120
  ttlSecondsAfterFinished: 300
  template:
    metadata:
      labels:
        kubeclaw.io/workload: "true"
    spec:
      restartPolicy: Never
      automountServiceAccountToken: false
      dnsPolicy: "None"
      dnsConfig:
        nameservers: ["10.96.0.53"]
      volumes:
        - name: ca
          secret:
            secretName: dynamic-ca
      containers:
        - name: probe
          image: curlimages/curl:8.10.1
          env:
            - name: HTTPS_PROXY
              value: "{proxy_url}"
          volumeMounts:
            - name: ca
              mountPath: /ca
              readOnly: true
          command: ["/bin/sh", "-c", "{script}"]
"#
    )
}

/// One curl probe. `proxy_url` is the `HTTPS_PROXY` value (a URL without userinfo tests the no-credential 407). The
/// dynamic-ca Secret is mounted at /ca so `--cacert /ca/ca.pem` validates the fixture's certificate.
fn run_probe(label: &str, proxy_url: &str, target: &str) -> Result<Probe> {
    let name = format!("proxy-{label}-{}", std::process::id());
    let logs = support::probe(&probe_spec(), &probe_script(target), &[("HTTPS_PROXY", proxy_url)], || run_probe_job_logs(&name, proxy_url, target))?;
    parse_probe(&name, &logs)
}

fn run_probe_job_logs(name: &str, proxy_url: &str, target: &str) -> Result<String> {
    let _guard = JobGuard(name.to_string());
    let _ = kubectl_cmd().args(["delete", "job", &name, "-n", NAMESPACE, "--ignore-not-found", "--wait=true", "--timeout=30s"]).output();
    let manifest = probe_manifest(&name, proxy_url, target);
    kubectl_apply(&manifest)?;
    let deadline = Instant::now() + Duration::from_secs(150);
    loop {
        // A transient API error retries until the deadline instead of aborting the test.
        let v: serde_json::Value = kubectl(&["get", "job", &name, "-n", NAMESPACE, "-o", "json"])
            .ok()
            .and_then(|j| serde_json::from_str(&j).ok())
            .unwrap_or(serde_json::Value::Null);
        if v["status"]["succeeded"].as_i64().unwrap_or(0) >= 1 || v["status"]["failed"].as_i64().unwrap_or(0) >= 1 {
            break;
        }
        ensure!(Instant::now() < deadline, "HARNESS_BROKEN: probe Job {name} never completed");
        std::thread::sleep(Duration::from_secs(2));
    }
    kubectl(&["logs", &format!("job/{name}"), "-n", NAMESPACE])
}

fn parse_probe(name: &str, logs: &str) -> Result<Probe> {
    let mut p = Probe { status: String::new(), connect: String::new(), exit: String::new(), body: String::new() };
    let mut in_body = false;
    for line in logs.lines() {
        if in_body {
            p.body.push_str(line);
            p.body.push('\n');
        } else if line == "BODY=" {
            in_body = true;
        } else if let Some(s) = line.strip_prefix("STATUS=") {
            p.status = s.trim().to_string();
        } else if let Some(s) = line.strip_prefix("CONNECT=") {
            p.connect = s.trim().to_string();
        } else if let Some(s) = line.strip_prefix("EXIT=") {
            p.exit = s.trim().to_string();
        }
    }
    ensure!(!p.exit.is_empty(), "HARNESS_BROKEN: probe {name} produced no EXIT= line: {logs}");
    Ok(p)
}

/// The pinned H11 audit shape, selected by principal, entry, host and the decision tail.
fn open_line(l: &str, principal: &str, entry: &str, host: &str, tail: &str) -> bool {
    l.contains(&format!(
        "kubeclaw-broker: tunnel_audit event=connect kind=public principal={principal} workload=https-proxy-workload entry={entry} host={host} "
    )) && l.contains(tail)
}

fn count_open(principal: &str, entry: &str, host: &str, tail: &str) -> Result<usize> {
    count_matching_log_lines("broker", |l| open_line(l, principal, entry, host, tail))
}

fn expect_new_open(principal: &str, entry: &str, host: &str, tail: &str, before: usize) -> Result<()> {
    wait_for_a_new_matching_log_line("broker", before, |l| open_line(l, principal, entry, host, tail), Duration::from_secs(20))
}

#[test]
fn curl_with_https_proxy_fetches_through_an_admitted_public_host_and_is_audited() -> Result<()> {
    ensure_control_plane()?;
    let pr = principal("allowed");
    let tok = mint(shared_ring(), "https-proxy-workload", &pr, &[PROBE_ENTRY], 120)?;
    let host = format!("api.acme.test:{PORT}");
    let tail = "dest=192.168.58.13:8443 decision=allowed reason=-";
    let before = count_open(&pr, PROBE_ENTRY, &host, tail)?;
    let is_close = |l: &str| {
        l.contains(&format!("event=close kind=public principal={pr} workload=https-proxy-workload entry={PROBE_ENTRY} host={host} "))
            && l.contains(" bytes_sent=")
            && l.ends_with(" decision=closed reason=-")
    };
    let close_before = count_matching_log_lines("broker", is_close)?;
    let p = run_probe("ok", &format!("http://k:{tok}@{}", broker_authority()), &format!("https://api.acme.test:{PORT}/get"))?;
    ensure!(
        p.exit == "0" && p.status == "200" && p.connect == "200",
        "expected a 200 through the tunnel: exit={} status={} connect={}", p.exit, p.status, p.connect
    );
    // go-httpbin echoes the URL it served: the 200 came from the fixture, TLS verified end to end against the acme CA.
    ensure!(p.body.contains(&format!("api.acme.test:{PORT}/get")), "not the fixture's answer: {}", p.body);
    expect_new_open(&pr, PROBE_ENTRY, &host, tail, before)?;
    wait_for_a_new_matching_log_line("broker", close_before, is_close, Duration::from_secs(20))
}

#[test]
fn curl_to_a_host_outside_the_entry_is_refused_at_connect() -> Result<()> {
    ensure_control_plane()?;
    let pr = principal("outside");
    let ring = shared_ring();
    let bad_host = format!("other.acme.test:{PORT}");
    let tail = "dest=- decision=denied reason=not_admitted";
    let before = count_open(&pr, "unknown", &bad_host, tail)?;
    let tok = mint(ring, "https-proxy-workload", &pr, &[PROBE_ENTRY], 120)?;
    let p = run_probe("outside", &format!("http://k:{tok}@{}", broker_authority()), &format!("https://other.acme.test:{PORT}/get"))?;
    ensure!(p.exit == "56" && p.connect == "403", "expected curl exit 56 / CONNECT 403, got exit={} connect={} status={}", p.exit, p.connect, p.status);
    expect_new_open(&pr, "unknown", &bad_host, tail, before)?;
    // Control: the same name through the any_public entry succeeds, so the refusal above was the host list and nothing else.
    let tok_open = mint(ring, "https-proxy-workload", &pr, &[OPEN_ENTRY], 120)?;
    let ok = run_probe("outside-ctl", &format!("http://k:{tok_open}@{}", broker_authority()), &format!("https://other.acme.test:{PORT}/get"))?;
    ensure!(ok.exit == "0" && ok.status == "200", "control: expected 200, got exit={} status={}", ok.exit, ok.status);
    Ok(())
}

#[test]
fn curl_without_a_proxy_credential_gets_the_407_challenge() -> Result<()> {
    ensure_control_plane()?;
    let denied = |l: &str| {
        l.contains("kind=public principal=anonymous workload=- entry=unknown host=api.acme.test:8443 dest=- decision=denied reason=no_credential")
    };
    let before = count_matching_log_lines("broker", denied)?;
    let p = run_probe("nocred", &format!("http://{}", broker_authority()), &format!("https://api.acme.test:{PORT}/get"))?;
    ensure!(p.exit == "56" && p.connect == "407", "expected exit 56 / CONNECT 407, got exit={} connect={}", p.exit, p.connect);
    wait_for_a_new_matching_log_line("broker", before, denied, Duration::from_secs(20))
}

// ---------- (2) a coordinator-launched tool Job ----------

/// Removes a temp file on drop (panic-safe).
struct TempFile(std::path::PathBuf);
impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Kills the `kubectl get jobs --watch` child on drop; its capture file is a `TempFile` held by the caller.
struct Watch(Child);
impl Drop for Watch {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A foreground Job is deleted ~0.5 s after the call returns, so the Job object must be captured while it exists.
fn watch_jobs(path: &std::path::Path) -> Result<Watch> {
    let out = std::fs::File::create(path)?;
    let child = kubectl_cmd()
        .args(["-n", NAMESPACE, "get", "jobs", "-l", &format!("kubeclaw.io/tool={TOOL}"), "-o", "json", "--watch"])
        .stdout(Stdio::from(out))
        .stderr(Stdio::null())
        .spawn()
        .context("starting kubectl get jobs --watch")?;
    Ok(Watch(child))
}

/// True if `s` contains something shaped like a JWT: `eyJ` followed by 15+ base64url characters and a dot.
fn has_jwt_shape(s: &str) -> bool {
    s.match_indices("eyJ").any(|(i, _)| {
        let rest = &s[i + 3..];
        let n = rest.bytes().take_while(|b| b.is_ascii_alphanumeric() || *b == b'-' || *b == b'_').count();
        n >= 15 && rest.as_bytes().get(n) == Some(&b'.')
    })
}

#[test]
fn a_tool_job_naming_a_public_entry_fetches_through_the_injected_proxy_and_holds_no_token() -> Result<()> {
    ensure_control_plane()?;
    let _ring = shared_ring();
    let credential = seed_e2e_fixture(CHANNEL, USER, &[TOOL], &[(TOOL, "tool-http-get:e2e", PROBE_ENTRY)])?;
    let ca_pem = {
        let b64 = kubectl(&["-n", NAMESPACE, "get", "secret", "dynamic-ca", "-o", "jsonpath={.data.ca\\.pem}"])?;
        let mut child = std::process::Command::new("base64").arg("-d").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()?;
        child.stdin.take().unwrap().write_all(b64.trim().as_bytes())?;
        let mut s = String::new();
        child.stdout.take().unwrap().read_to_string(&mut s)?;
        child.wait()?;
        ensure!(s.contains("BEGIN CERTIFICATE"), "dynamic-ca ca.pem not readable: {s:?}");
        s
    };
    let credential_file = write_temp_credential("https-proxy", &credential);
    let _credential_guard = TempFile(credential_file.clone());
    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start(&binary, &format!("http://127.0.0.1:{}", coord_pf.local_port), CHANNEL, &credential_file)?;

    let watch_file = std::env::temp_dir().join(format!("https-proxy-jobs-{}.json", std::process::id()));
    let _watch_file_guard = TempFile(watch_file.clone());
    let _watch = watch_jobs(&watch_file)?;
    std::thread::sleep(Duration::from_secs(2)); // let the watch establish before the Job exists

    // x.pub.acme.test is used only by this test; with the principal uuid below the selector can only match the tool Job.
    let host = "x.pub.acme.test:8443";
    // The token's `sub` is the seeded user's principal uuid.
    let principal_id = psql_scalar(&format!("SELECT id FROM \"user\" WHERE username = '{USER}'"))?;
    ensure!(!principal_id.trim().is_empty(), "principal {USER} not found");
    let principal_id = principal_id.trim().to_string();
    let line = |l: &str| {
        l.contains(&format!("kubeclaw-broker: tunnel_audit event=connect kind=public principal={principal_id} workload="))
            && l.contains(&format!(" entry={PROBE_ENTRY} host={host} "))
            && l.contains("decision=allowed reason=-")
    };
    let before = count_matching_log_lines("broker", line)?;
    let args = json!({"url": format!("https://{host}/get"), "ca_pem": ca_pem});
    let text = adapter.say(NATIVE_USER, &unique("proxy-conv"), &format!("CALL_TOOL:{TOOL}:{args}"), &unique("proxy-key"))?;
    // Content only go-httpbin returns: its JSON `url` field echoes the requested URL and it has a `headers` object. The tool's
    // own failure text (`request failed: ... (https://x.pub.acme.test:8443/get)`) is not JSON and fails this parse.
    let body = first_json_object(&text)
        .map_err(|e| anyhow::anyhow!("the tool result is not the fixture's JSON ({e}): {text}"))?;
    ensure!(body["url"] == format!("https://{host}/get") && body["headers"].is_object(), "not go-httpbin's answer: {text}");
    wait_for_a_new_matching_log_line("broker", before, line, Duration::from_secs(20))?;
    // Control: a VALID but unrelated CA must fail certificate verification, so the fixture CA above is load-bearing. The
    // CONNECT is still admitted (the broker is a blind tunnel), so a second allowed open line appears for the same host.
    let before_bad = count_matching_log_lines("broker", line)?;
    let bad_args = json!({"url": format!("https://{host}/get"), "ca_pem": UNRELATED_CA_PEM});
    let bad = adapter.say(NATIVE_USER, &unique("proxy-conv"), &format!("CALL_TOOL:{TOOL}:{bad_args}"), &unique("proxy-key"))?;
    let lower = bad.to_ascii_lowercase();
    ensure!(!lower.contains("parsing ca_pem"), "the control's CA did not parse (the control proves nothing): {bad}");
    ensure!(lower.contains("request failed"), "expected the tool's fetch-error result: {bad}");
    ensure!(
        lower.contains("certificate") || lower.contains("unknownissuer") || lower.contains("invalid peer"),
        "expected a certificate-verification error: {bad}"
    );
    ensure!(first_json_object(&bad).map(|v| v["url"].is_null()).unwrap_or(true), "a wrong CA still produced the fixture's answer: {bad}");
    wait_for_a_new_matching_log_line("broker", before_bad, line, Duration::from_secs(20))?;

    // The Job object (captured while it existed) names a secretKeyRef and holds no token text.
    std::thread::sleep(Duration::from_secs(1));
    let captured = std::fs::read_to_string(&watch_file).context("reading the captured Job objects")?;
    ensure!(captured.contains("KUBECLAW_PROXY_TOKEN") && captured.contains("\"secretKeyRef\""), "no proxy env captured: {captured}");
    ensure!(
        captured.contains(&format!("http://kubeclaw:$(KUBECLAW_PROXY_TOKEN)@{}", broker_authority())),
        "the HTTPS_PROXY template is missing or wrong"
    );
    ensure!(!has_jwt_shape(&captured), "a JWT-shaped string is in the Job object");
    Ok(())
}

/// Non-cluster check that the probe manifest renders to the intended structure (indentation is load-bearing).
#[test]
fn probe_manifest_yaml_has_the_intended_structure() {
    let m = probe_manifest("n", "http://k:t@b:8443", "https://h/get");
    let v: serde_json::Value = serde_yaml::from_str(&m).expect("manifest is valid YAML");
    assert_eq!(v["metadata"]["name"], "n");
    assert_eq!(v["spec"]["backoffLimit"], 0);
    let pod = &v["spec"]["template"]["spec"];
    assert_eq!(pod["volumes"][0]["secret"]["secretName"], "dynamic-ca");
    assert_eq!(pod["containers"][0]["env"][0]["name"], "HTTPS_PROXY");
    assert_eq!(pod["containers"][0]["volumeMounts"][0]["mountPath"], "/ca");
}

/// Non-cluster: the Job's `sh -c` argument is exactly the raw script the standing-pod exec path sends.
#[test]
fn job_script_equals_the_exec_script() {
    let m: serde_yaml::Value = serde_yaml::from_str(&probe_manifest("n", "http://k:t@b:8443", "https://h/get")).unwrap();
    assert_eq!(m["spec"]["template"]["spec"]["containers"][0]["command"][2].as_str().unwrap(), probe_script("https://h/get"));
}

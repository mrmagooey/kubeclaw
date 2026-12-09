// e2e/tests/tcp_entries.rs
//
// tcp catalog entries (docs/specs/2026-10-26-v2-tcp-entries.md section 7). (a) A stock `curlimages/curl` probe Job
// opens a CONNECT tunnel to the plain-TCP fixture 192.168.58.10:18080 (range-target-ext) by IP LITERAL through the
// `tcp-literal` entry, pipes a raw request into it and asserts on the raw bytes that come back; a literal outside the
// entry's cidrs and a port outside its ports are refused kind=tcp. (b) A coordinator-launched tool Job whose
// credentials name `tcp-name` has KUBECLAW_PROXY_HOSTPORT in its Job object and reaches the https fixture by NAME
// (x.tcp.acme.test) through the injected HTTPS_PROXY. Run with `-- --test-threads=1`.
mod support;

use std::io::{Read, Write};
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use support::*;

const LITERAL_ENTRY: &str = "tcp-literal";
const NAME_ENTRY: &str = "tcp-name";
const PUBLIC_ENTRY: &str = "public-probe"; // the control: admits api.acme.test and *.pub.acme.test, not x.tcp.acme.test
const FIXTURE: &str = "192.168.58.10:18080";
const TOOL: &str = "tcp_get";
const CONTROL_TOOL: &str = "tcp_get_public";
const CHANNEL: &str = "tcp-http";
const USER: &str = "tcp-user";
const NATIVE_USER: &str = "e2e-user";

fn principal(test: &str) -> String {
    format!("e2e-tcp-{test}-{}", std::process::id())
}

fn broker_authority() -> String {
    format!("broker.{NAMESPACE}.svc.cluster.local:8443")
}

struct JobGuard(String);
impl Drop for JobGuard {
    fn drop(&mut self) {
        let _ = kubectl_cmd()
            .args([
                "delete",
                "job",
                &self.0,
                "-n",
                NAMESPACE,
                "--ignore-not-found",
                "--wait=false",
            ])
            .output();
    }
}

struct Probe {
    connect: String,
    exit: String,
    body: String,
}

/// The probe pipes a raw HTTP/1.0 request (with `Connection: close`, so the fixture ends the stream and the probe
/// exits 0 rather than waiting out `--max-time`) into `curl --proxytunnel telnet://<target>`: the broker only ever sees
/// an opaque stream, and the bytes the fixture answers with (its status line and body) prove the pipe end to end.
/// The raw script `sh -c` receives (one definition for the Job and the standing-pod exec). The `\r\n` below are real CR/LF inside the
/// single-quoted printf argument, which is what the Job's YAML decoding delivered before; this is intended.
fn probe_script(proxy_url: &str, target: &str) -> String {
    format!(
        "printf 'GET /get HTTP/1.0\r\nHost: fixture\r\nConnection: close\r\n\r\n' | curl -s -o /tmp/b -w 'CONNECT=%{{http_connect}}\n' --max-time 20 --proxytunnel -x '{proxy_url}' 'telnet://{target}'; \
         echo EXIT=$?; echo 'BODY='; head -c 4000 /tmp/b; true"
    )
}

fn probe_manifest(name: &str, proxy_url: &str, target: &str) -> String {
    let script = support::yaml_dq(&probe_script(proxy_url, target));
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
      containers:
        - name: probe
          image: curlimages/curl:8.10.1
          command: ["/bin/sh", "-c", "{script}"]
"#
    )
}

fn run_probe(label: &str, proxy_url: &str, target: &str) -> Result<Probe> {
    let name = format!("tcp-{label}-{}", std::process::id());
    let spec = support::ProbeSpec::curl(&[("kubeclaw.io/workload", "true")], true);
    let logs = support::probe(&spec, &probe_script(proxy_url, target), &[], || run_probe_job_logs(&name, proxy_url, target))?;
    parse_probe(&name, &logs)
}

fn run_probe_job_logs(name: &str, proxy_url: &str, target: &str) -> Result<String> {
    let _guard = JobGuard(name.to_string());
    let _ = kubectl_cmd()
        .args([
            "delete",
            "job",
            &name,
            "-n",
            NAMESPACE,
            "--ignore-not-found",
            "--wait=true",
            "--timeout=30s",
        ])
        .output();
    kubectl_apply(&probe_manifest(&name, proxy_url, target))?;
    let deadline = Instant::now() + Duration::from_secs(150);
    loop {
        let v: Value = kubectl(&["get", "job", &name, "-n", NAMESPACE, "-o", "json"])
            .ok()
            .and_then(|j| serde_json::from_str(&j).ok())
            .unwrap_or(Value::Null);
        if v["status"]["succeeded"].as_i64().unwrap_or(0) >= 1 || v["status"]["failed"].as_i64().unwrap_or(0) >= 1 {
            break;
        }
        ensure!(
            Instant::now() < deadline,
            "HARNESS_BROKEN: probe Job {name} never completed"
        );
        std::thread::sleep(Duration::from_secs(2));
    }
    kubectl(&["logs", &format!("job/{name}"), "-n", NAMESPACE])
}

fn parse_probe(name: &str, logs: &str) -> Result<Probe> {
    let mut p = Probe {
        connect: String::new(),
        exit: String::new(),
        body: String::new(),
    };
    let mut in_body = false;
    for line in logs.lines() {
        if in_body {
            p.body.push_str(line);
            p.body.push('\n');
        } else if line == "BODY=" {
            in_body = true;
        } else if let Some(s) = line.strip_prefix("CONNECT=") {
            p.connect = s.trim().to_string();
        } else if let Some(s) = line.strip_prefix("EXIT=") {
            p.exit = s.trim().to_string();
        }
    }
    ensure!(
        !p.exit.is_empty(),
        "HARNESS_BROKEN: probe {name} produced no EXIT= line: {logs}"
    );
    Ok(p)
}

/// The pinned T10 audit shape, selected by kind, principal, entry, host and the decision tail.
fn open_line(l: &str, principal: &str, entry: &str, host: &str, tail: &str) -> bool {
    // `workload=` (the token's workload claim: the probe's, or a tool Job's own) sits between principal and entry.
    l.contains(&format!(
        "kubeclaw-broker: tunnel_audit event=connect kind=tcp principal={principal} workload="
    )) && l.contains(&format!(" entry={entry} host={host} "))
        && l.contains(tail)
}

#[test]
fn curl_tunnels_raw_bytes_to_a_fixture_by_ip_literal_and_is_audited_kind_tcp() -> Result<()> {
    ensure_control_plane()?;
    let pr = principal("lit");
    let tok = mint(shared_ring(), "tcp-entries-workload", &pr, &[LITERAL_ENTRY], 120)?;
    let tail = format!("dest={FIXTURE} decision=allowed reason=-");
    let before = count_matching_log_lines("broker", |l| open_line(l, &pr, LITERAL_ENTRY, FIXTURE, &tail))?;
    let is_close = |l: &str| {
        l.contains(&format!(
            "event=close kind=tcp principal={pr} workload=tcp-entries-workload entry={LITERAL_ENTRY} host={FIXTURE} "
        )) && l.contains(" bytes_sent=")
            && l.ends_with(" decision=closed reason=-")
    };
    let close_before = count_matching_log_lines("broker", is_close)?;
    let p = run_probe("lit", &format!("http://k:{tok}@{}", broker_authority()), FIXTURE)?;
    ensure!(
        p.exit == "0" && p.connect == "200",
        "expected a 200 CONNECT and a clean exit: exit={} connect={} body={}",
        p.exit,
        p.connect,
        p.body
    );
    // The raw bytes the fixture wrote back through the opaque pipe: its HTTP status line and go-httpbin's JSON.
    ensure!(
        p.body.starts_with("HTTP/1.0 200") || p.body.starts_with("HTTP/1.1 200"),
        "not the fixture's raw status line: {}",
        p.body
    );
    ensure!(
        p.body.contains("\"url\"") && p.body.contains("/get"),
        "not go-httpbin's answer: {}",
        p.body
    );
    wait_for_a_new_matching_log_line(
        "broker",
        before,
        |l| open_line(l, &pr, LITERAL_ENTRY, FIXTURE, &tail),
        Duration::from_secs(20),
    )?;
    wait_for_a_new_matching_log_line("broker", close_before, is_close, Duration::from_secs(20))
}

#[test]
fn a_literal_or_port_outside_the_entry_is_refused_kind_tcp() -> Result<()> {
    ensure_control_plane()?;
    let pr = principal("out");
    let ring = shared_ring();
    let tok = mint(ring, "tcp-entries-workload", &pr, &[LITERAL_ENTRY], 120)?;
    let proxy = format!("http://k:{tok}@{}", broker_authority());
    // 192.168.58.14 is inside the broker-egress /24 and outside the entry's /32; 18081 is outside its ports.
    for (label, target) in [("addr", "192.168.58.14:18080"), ("port", "192.168.58.10:18081")] {
        let tail = "dest=- decision=denied reason=not_admitted";
        let before = count_matching_log_lines("broker", |l| open_line(l, &pr, "unknown", target, tail))?;
        let p = run_probe(&format!("out-{label}"), &proxy, target)?;
        ensure!(
            p.connect == "403" && p.exit != "0",
            "{label}: expected CONNECT 403 and a non-zero exit: connect={} exit={}",
            p.connect,
            p.exit
        );
        wait_for_a_new_matching_log_line(
            "broker",
            before,
            |l| open_line(l, &pr, "unknown", target, tail),
            Duration::from_secs(20),
        )?;
    }
    // Control: the same token and the in-entry literal and port succeed, so the refusals above were the address / port
    // alone.
    let ok = run_probe("out-ctl", &proxy, FIXTURE)?;
    ensure!(
        ok.connect == "200" && ok.exit == "0",
        "control: connect={} exit={}",
        ok.connect,
        ok.exit
    );
    Ok(())
}

// ---------- (b) a coordinator-launched tool Job ----------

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

/// A foreground Job is deleted ~0.5 s after the call returns, so the Job object must be captured while it exists.
fn watch_jobs(path: &std::path::Path) -> Result<Watch> {
    let out = std::fs::File::create(path)?;
    let child = kubectl_cmd()
        .args([
            "-n",
            NAMESPACE,
            "get",
            "jobs",
            "-l",
            &format!("kubeclaw.io/tool={TOOL}"),
            "-o",
            "json",
            "--watch",
        ])
        .stdout(Stdio::from(out))
        .stderr(Stdio::null())
        .spawn()
        .context("starting kubectl get jobs --watch")?;
    Ok(Watch(child))
}

/// Every container `env` array in the captured stream (the stream is concatenated JSON documents, objects or Lists).
fn env_arrays(captured: &str) -> Vec<Vec<Value>> {
    fn walk(v: &Value, out: &mut Vec<Vec<Value>>) {
        match v {
            Value::Object(m) => {
                for (k, child) in m {
                    match (k.as_str(), child) {
                        ("env", Value::Array(a)) => out.push(a.clone()),
                        _ => walk(child, out),
                    }
                }
            }
            Value::Array(a) => a.iter().for_each(|c| walk(c, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    for doc in serde_json::Deserializer::from_str(captured)
        .into_iter::<Value>()
        .flatten()
    {
        walk(&doc, &mut out);
    }
    out
}

fn has_jwt_shape(s: &str) -> bool {
    s.match_indices("eyJ").any(|(i, _)| {
        let rest = &s[i + 3..];
        let n = rest
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'-' || *b == b'_')
            .count();
        n >= 15 && rest.as_bytes().get(n) == Some(&b'.')
    })
}

#[test]
fn a_tool_job_naming_a_tcp_entry_gets_the_hostport_var_and_reaches_the_https_fixture_by_name() -> Result<()> {
    ensure_control_plane()?;
    let _ring = shared_ring();
    let credential = seed_e2e_fixture(
        CHANNEL,
        USER,
        &[TOOL, CONTROL_TOOL],
        &[
            (TOOL, "tool-http-get:e2e", NAME_ENTRY),
            (CONTROL_TOOL, "tool-http-get:e2e", PUBLIC_ENTRY),
        ],
    )?;
    let ca_pem = {
        let b64 = kubectl(&[
            "-n",
            NAMESPACE,
            "get",
            "secret",
            "dynamic-ca",
            "-o",
            "jsonpath={.data.ca\\.pem}",
        ])?;
        let mut child = std::process::Command::new("base64")
            .arg("-d")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        child.stdin.take().unwrap().write_all(b64.trim().as_bytes())?;
        let mut s = String::new();
        child.stdout.take().unwrap().read_to_string(&mut s)?;
        child.wait()?;
        ensure!(s.contains("BEGIN CERTIFICATE"), "dynamic-ca ca.pem not readable: {s:?}");
        s
    };
    let credential_file = write_temp_credential("tcp-entries", &credential);
    let _credential_guard = TempFile(credential_file.clone());
    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start(
        &binary,
        &format!("http://127.0.0.1:{}", coord_pf.local_port),
        CHANNEL,
        &credential_file,
    )?;

    let watch_file = std::env::temp_dir().join(format!("tcp-entries-jobs-{}.json", std::process::id()));
    let _watch_file_guard = TempFile(watch_file.clone());
    let _watch = watch_jobs(&watch_file)?;
    std::thread::sleep(Duration::from_secs(2)); // let the watch establish before the Job exists

    // x.tcp.acme.test is used only by this test. The token's `sub` is the seeded user's principal uuid.
    let host = "x.tcp.acme.test:8443";
    let principal_id = psql_scalar(&format!("SELECT id FROM \"user\" WHERE username = '{USER}'"))?;
    ensure!(!principal_id.trim().is_empty(), "principal {USER} not found");
    let principal_id = principal_id.trim().to_string();
    let tcp_open = |l: &str| {
        open_line(
            l,
            &principal_id,
            NAME_ENTRY,
            host,
            "dest=192.168.58.13:8443 decision=allowed reason=-",
        )
    };
    let before = count_matching_log_lines("broker", tcp_open)?;
    let args = json!({"url": format!("https://{host}/get"), "ca_pem": ca_pem});
    let text = adapter.say(
        NATIVE_USER,
        &unique("tcp-conv"),
        &format!("CALL_TOOL:{TOOL}:{args}"),
        &unique("tcp-key"),
    )?;
    let body = first_json_object(&text)
        .map_err(|e| anyhow::anyhow!("the tool result is not the fixture's JSON ({e}): {text}"))?;
    ensure!(
        body["url"] == format!("https://{host}/get") && body["headers"].is_object(),
        "not go-httpbin's answer: {text}"
    );
    wait_for_a_new_matching_log_line("broker", before, tcp_open, Duration::from_secs(20))?;

    // Control: the same URL from a tool whose credential is only the PUBLIC entry is refused at CONNECT (the public
    // entry's hosts do not name x.tcp.acme.test), so the success above was the tcp entry's admission and nothing else.
    let denied = |l: &str| {
        l.contains(&format!("kind=public principal={principal_id} workload="))
            && l.contains(&format!(
                " entry=unknown host={host} dest=- decision=denied reason=not_admitted"
            ))
    };
    let denied_before = count_matching_log_lines("broker", denied)?;
    let ctl = adapter.say(
        NATIVE_USER,
        &unique("tcp-conv"),
        &format!("CALL_TOOL:{CONTROL_TOOL}:{args}"),
        &unique("tcp-key"),
    )?;
    // No body check: the refused CONNECT surfaces as a tool error whose text is not JSON, so the broker's denied audit
    // line below is the assertion. The tool result must at least not be the fixture's answer.
    ensure!(!ctl.contains("\"headers\""), "the control reached the fixture: {ctl}");
    wait_for_a_new_matching_log_line("broker", denied_before, denied, Duration::from_secs(20))?;

    // The Job object (captured while it existed): all four variables in order, HOSTPORT is the broker authority, no
    // token text.
    std::thread::sleep(Duration::from_secs(1));
    let captured = std::fs::read_to_string(&watch_file).context("reading the captured Job objects")?;
    let injected: Vec<Vec<Value>> = env_arrays(&captured)
        .into_iter()
        .filter(|e| e.iter().any(|v| v["name"] == "KUBECLAW_PROXY_HOSTPORT"))
        .collect();
    ensure!(
        !injected.is_empty(),
        "no Job env with KUBECLAW_PROXY_HOSTPORT captured: {captured}"
    );
    for env in &injected {
        let names: Vec<&str> = env.iter().filter_map(|v| v["name"].as_str()).collect();
        let at = names
            .iter()
            .position(|n| *n == "KUBECLAW_PROXY_TOKEN")
            .context("KUBECLAW_PROXY_TOKEN missing")?;
        ensure!(
            names[at..]
                == [
                    "KUBECLAW_PROXY_TOKEN",
                    "HTTPS_PROXY",
                    "https_proxy",
                    "KUBECLAW_PROXY_HOSTPORT",
                    "HOME",
                    "TMPDIR"
                ],
            "wrong injected order: {names:?}"
        );
        let hostport = env.iter().find(|v| v["name"] == "KUBECLAW_PROXY_HOSTPORT").unwrap();
        ensure!(
            hostport["value"] == broker_authority(),
            "KUBECLAW_PROXY_HOSTPORT is not the broker authority: {hostport}"
        );
        ensure!(hostport.get("valueFrom").is_none(), "HOSTPORT must be a plain value");
    }
    ensure!(captured.contains("\"secretKeyRef\""), "the token is not a secretKeyRef");
    ensure!(!has_jwt_shape(&captured), "a JWT-shaped string is in the Job object");
    Ok(())
}

/// Non-cluster check that the probe manifest renders to the intended structure (indentation is load-bearing).
#[test]
fn probe_manifest_yaml_has_the_intended_structure() {
    let m = probe_manifest("n", "http://k:t@b:8443", "192.168.58.10:18080");
    let v: Value = serde_yaml::from_str(&m).expect("manifest is valid YAML");
    assert_eq!(v["metadata"]["name"], "n");
    assert_eq!(v["spec"]["backoffLimit"], 0);
    let c = &v["spec"]["template"]["spec"]["containers"][0];
    assert_eq!(c["image"], "curlimages/curl:8.10.1");
    let script = c["command"][2].as_str().unwrap();
    assert!(
        script.contains("--proxytunnel")
            && script.contains("telnet://192.168.58.10:18080")
            && script.contains("-x 'http://k:t@b:8443'"),
        "{script}"
    );
    assert!(
        script.contains("GET /get HTTP/1.0") && script.contains("Connection: close"),
        "{script}"
    );
}

/// Non-cluster: the Job's `sh -c` argument is exactly the raw script the standing-pod exec path sends (real CR/LF included).
#[test]
fn job_script_equals_the_exec_script() {
    let m: serde_yaml::Value = serde_yaml::from_str(&probe_manifest("n", "http://k:t@b:8443", "h:9000")).unwrap();
    let got = m["spec"]["template"]["spec"]["containers"][0]["command"][2].as_str().unwrap();
    assert_eq!(got, probe_script("http://k:t@b:8443", "h:9000"));
    assert!(got.contains("HTTP/1.0\r\nHost"));
}

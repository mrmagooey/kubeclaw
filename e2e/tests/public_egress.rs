// e2e/tests/public_egress.rs
//
// Public egress (docs/specs/2026-10-24-v2-public-egress.md section 7.3): probe Jobs (raw manifests, curl through the broker)
// against the `public-probe` and `public-open` catalog entries of e2e/manifests/broker-catalog-patch.yaml, with the
// secret-backends HTTPS fixture (acme-https-ext, go-httpbin at 192.168.58.13:8443) behind the fake `acme.test` DNS zone.
// Requires the cluster from `cd e2e && ./cluster-up.sh` (which runs `bash e2e/secret-backends-up.sh pre|post`, applies
// e2e/manifests and restarts fake-public-dns) with the broker and coordinator images built from this branch; run with
// `-- --test-threads=1`.
//
// The startup refusal (a public entry with KUBECLAW_INTERNAL_RANGES unset) is NOT an e2e test: this catalog already holds a Range
// entry, so range_egress.rs `broker_refuses_to_start_without_declared_internal_ranges` cannot tell the two apart. The
// process-level `crates/broker/tests/public_startup.rs` covers it.
//
// Every test calls ensure_control_plane(); every probe Job is deleted by a Drop guard (panic-safe).
mod support;

use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, ensure, Context, Result};
use kubeclaw_broker::KeyRing;
use support::{
    count_matching_log_lines, deployment_logs, ensure_control_plane, kubectl, kubectl_apply, kubectl_cmd, shared_ring,
    wait_for_a_new_matching_log_line, NAMESPACE,
};

const PROBE_ENTRY: &str = "public-probe";
const OPEN_ENTRY: &str = "public-open";
const PORT: u16 = 8443;

/// One principal per test, so a test's audit-line wait can only be satisfied by its own requests (tests may run in
/// parallel). Only [a-z0-9-]: the broker's audit escaping (spaces, `=`) is then the identity, and `principal=<p> ` matches.
fn principal(test: &str) -> String {
    format!("e2e-pub-{test}-{}", std::process::id())
}

fn token(ring: &KeyRing, principal: &str, creds: &[&str]) -> Result<String> {
    support::mint(ring, "public-probe-workload", principal, creds, 120)
}

fn broker_url(path: &str) -> String {
    format!("http://broker.{NAMESPACE}.svc.cluster.local:8443{path}")
}

// ---------- probe Jobs ----------

struct Probe {
    status: u16,
    location: Option<String>,
    body: String,
}

/// Deletes the probe Job when dropped, so a panic or an early `?` cannot leave one behind.
struct JobGuard(String);

impl Drop for JobGuard {
    fn drop(&mut self) {
        let _ = kubectl_cmd().args(["delete", "job", &self.0, "-n", NAMESPACE, "--ignore-not-found", "--wait=false"]).output();
    }
}

/// The raw script `sh -c` receives (the Job's YAML decodes `\\n`/`\\r` to real newline/CR; both forms mean the same to curl and tr).
fn probe_script(url: &str, token: Option<&str>) -> String {
    let header = token.map(|t| format!("-H 'x-kubeclaw-token: {t}' ")).unwrap_or_default();
    format!(
        "curl -s -o /tmp/b -D /tmp/h -w 'STATUS=%{{http_code}}\n' --max-time 15 {header}'{url}'; \
         grep -i '^location:' /tmp/h | tr -d '\r'; echo 'BODY='; head -c 4000 /tmp/b; true"
    )
}

fn probe_manifest(name: &str, url: &str, token: Option<&str>) -> String {
    let script = support::yaml_dq(&probe_script(url, token));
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
  activeDeadlineSeconds: 60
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

fn wait_for_job(name: &str, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        let json = kubectl(&["get", "job", name, "-n", NAMESPACE, "-o", "json"])?;
        let v: serde_json::Value = serde_json::from_str(&json).context("kubectl get job was not JSON")?;
        if v["status"]["succeeded"].as_i64().unwrap_or(0) >= 1 || v["status"]["failed"].as_i64().unwrap_or(0) >= 1 {
            return Ok(());
        }
        ensure!(Instant::now() < deadline, "HARNESS_BROKEN: probe Job {name} never completed within {timeout:?}");
        std::thread::sleep(Duration::from_secs(2));
    }
}

fn parse_probe(name: &str, logs: &str) -> Result<Probe> {
    let (mut status, mut location, mut body, mut in_body) = (None, None, String::new(), false);
    for line in logs.lines() {
        if in_body {
            body.push_str(line);
            body.push('\n');
        } else if line == "BODY=" {
            in_body = true;
        } else if let Some(s) = line.strip_prefix("STATUS=") {
            status = s.trim().parse::<u16>().ok();
        } else if line.to_ascii_lowercase().starts_with("location:") {
            location = Some(line["location:".len()..].trim().to_string());
        }
    }
    let status = status.ok_or_else(|| anyhow!("HARNESS_BROKEN: probe {name} produced no STATUS= line: {logs}"))?;
    Ok(Probe { status, location, body })
}

fn run_probe(label: &str, url: &str, token: Option<&str>) -> Result<Probe> {
    let name = format!("pub-{label}-{}", std::process::id());
    let spec = support::ProbeSpec::curl(&[("kubeclaw.io/workload", "true")], true);
    let logs = support::probe(&spec, &probe_script(url, token), &[], || run_probe_job_logs(&name, url, token))?;
    parse_probe(&name, &logs)
}

fn run_probe_job_logs(name: &str, url: &str, token: Option<&str>) -> Result<String> {
    let _guard = JobGuard(name.to_string());
    let _ = kubectl_cmd().args(["delete", "job", &name, "-n", NAMESPACE, "--ignore-not-found", "--wait=true", "--timeout=30s"]).output();
    kubectl_apply(&probe_manifest(&name, url, token))?;
    wait_for_job(&name, Duration::from_secs(90))?;
    kubectl(&["logs", &format!("job/{name}"), "-n", NAMESPACE])
}

// ---------- broker audit lines ----------

fn line_matches(l: &str, principal: &str, entry: &str, tail: &str) -> bool {
    l.contains("kubeclaw-broker: audit ")
        && l.contains(&format!("audit principal={principal} workload="))
        && l.contains(&format!(" entry={entry} kind=public "))
        && l.contains(tail)
}

fn count_lines(principal: &str, entry: &str, tail: &str) -> Result<usize> {
    count_matching_log_lines("broker", |l| line_matches(l, principal, entry, tail))
}

fn expect_new_line(principal: &str, entry: &str, tail: &str, before: usize) -> Result<()> {
    wait_for_a_new_matching_log_line("broker", before, |l| line_matches(l, principal, entry, tail), Duration::from_secs(20))
}

/// echo-upstream's non-probe hits (copied from range_egress.rs): unreadable logs fail with their cause, never read as a count.
fn echo_upstream_non_probe_hits() -> Result<usize> {
    let logs = kubectl(&["logs", "deployment/echo-upstream", "-n", NAMESPACE]).context("reading echo-upstream's logs")?;
    ensure!(
        logs.contains("kube-probe"),
        "echo-upstream's logs are unreadable (no kube-probe line): {}",
        logs.lines().next().unwrap_or("<empty>")
    );
    Ok(logs.lines().filter(|l| !l.contains("kube-probe")).count())
}

// ---------- tests ----------

#[test]
fn public_allowed_fetch_succeeds() -> Result<()> {
    ensure_control_plane()?;
    let pr = principal("allowed_fetch_succeeds");
    let ring = shared_ring();
    let tok = token(ring, &pr, &[PROBE_ENTRY])?;
    for host in ["api.acme.test", "x.pub.acme.test"] {
        let tail = format!("host={host} port={PORT} decision=allowed status=200 reason=-");
        let before = count_lines(&pr, PROBE_ENTRY, &tail)?;
        let p = run_probe("allowed", &broker_url(&format!("/{PROBE_ENTRY}/{host}:{PORT}/get?probe=1")), Some(&tok))?;
        ensure!(p.status == 200, "{host}: expected 200, got {} ({})", p.status, p.body);
        // go-httpbin's /get echoes the url it served: this 200 came from the fixture, validated against `host`.
        ensure!(p.body.contains(&format!("{host}:{PORT}/get")), "{host}: not the fixture's answer: {}", p.body);
        expect_new_line(&pr, PROBE_ENTRY, &tail, before)?;
    }
    Ok(())
}

#[test]
fn public_host_outside_globs_is_refused() -> Result<()> {
    ensure_control_plane()?;
    let pr = principal("host_outside_globs_is_refused");
    let ring = shared_ring();
    let tail = format!("host=other.acme.test port={PORT} decision=denied status=- reason=not_admitted");
    let before = count_lines(&pr, PROBE_ENTRY, &tail)?;
    let p = run_probe("glob", &broker_url(&format!("/{PROBE_ENTRY}/other.acme.test:{PORT}/get")), Some(&token(ring, &pr, &[PROBE_ENTRY])?))?;
    ensure!(p.status == 403 && p.body.trim() == "destination not allowed", "expected 403 destination not allowed, got {} ({})", p.status, p.body);
    expect_new_line(&pr, PROBE_ENTRY, &tail, before)?;
    // Control: the same name on the any_public entry succeeds, so the refusal above was the glob and nothing else.
    let ok = run_probe("glob-ctl", &broker_url(&format!("/{OPEN_ENTRY}/other.acme.test:{PORT}/get")), Some(&token(ring, &pr, &[OPEN_ENTRY])?))?;
    ensure!(ok.status == 200, "control: expected 200, got {} ({})", ok.status, ok.body);
    Ok(())
}

#[test]
fn public_internal_and_cluster_names_are_refused() -> Result<()> {
    ensure_control_plane()?;
    let pr = principal("internal_and_cluster_names_are_refused");
    let ring = shared_ring();
    let tok = token(ring, &pr, &[OPEN_ENTRY])?;
    for name in ["cluster.acme.test", "private.acme.test"] {
        // cluster.acme.test -> 10.96.0.60 (inside KUBECLAW_INTERNAL_RANGES); private.acme.test -> 192.168.58.14 (private
        // space the entry did not open: only .13 is in its allow_private_cidrs).
        let tail = format!("host={name} port={PORT} decision=denied status=- reason=deny_list");
        let before = count_lines(&pr, OPEN_ENTRY, &tail)?;
        let p = run_probe("internal", &broker_url(&format!("/{OPEN_ENTRY}/{name}:{PORT}/get")), Some(&tok))?;
        ensure!(p.status == 403 && p.body.trim() == "destination not allowed", "{name}: got {} ({})", p.status, p.body);
        expect_new_line(&pr, OPEN_ENTRY, &tail, before)?;
    }
    // An IP literal (the fixture's own address) is refused before any resolution: host=- port=-.
    let tail = "host=- port=- decision=denied status=- reason=not_admitted";
    let before = count_lines(&pr, OPEN_ENTRY, tail)?;
    let p = run_probe("literal", &broker_url(&format!("/{OPEN_ENTRY}/192.168.58.13:{PORT}/get")), Some(&tok))?;
    ensure!(p.status == 403, "an IP literal must be refused, got {} ({})", p.status, p.body);
    expect_new_line(&pr, OPEN_ENTRY, tail, before)?;
    // Control: the fixture by NAME, on the same entry with the same token.
    let ok = run_probe("internal-ctl", &broker_url(&format!("/{OPEN_ENTRY}/api.acme.test:{PORT}/get")), Some(&tok))?;
    ensure!(ok.status == 200, "control: expected 200, got {} ({})", ok.status, ok.body);
    Ok(())
}

#[test]
fn public_redirect_is_not_followed() -> Result<()> {
    ensure_control_plane()?;
    let pr = principal("redirect_is_not_followed");
    let ring = shared_ring();
    let tok = token(ring, &pr, &[OPEN_ENTRY])?;
    let hits_before = echo_upstream_non_probe_hits()?;
    let target = format!("http://echo-upstream.{NAMESPACE}.svc.cluster.local:8080/get");
    let encoded = target.replace(':', "%3A").replace('/', "%2F");
    let p = run_probe(
        "redirect",
        &broker_url(&format!("/{OPEN_ENTRY}/api.acme.test:{PORT}/redirect-to?url={encoded}&status_code=302")),
        Some(&tok),
    )?;
    ensure!(p.status == 302, "the broker must return the upstream's 3xx unfollowed, got {} ({})", p.status, p.body);
    ensure!(
        p.location.as_deref().is_some_and(|l| l.contains("echo-upstream")),
        "the Location header must reach the caller: {:?}",
        p.location
    );
    ensure!(echo_upstream_non_probe_hits()? == hits_before, "echo-upstream saw a hit: the broker followed the redirect");
    // Control: the hit counter does move for a real request (otherwise "no new hit" proves nothing).
    let ctl = run_probe("redirect-ctl", &broker_url("/echo-passthrough/get"), None)?;
    ensure!(ctl.status == 200, "control: expected 200, got {}", ctl.status);
    ensure!(
        echo_upstream_non_probe_hits()? == hits_before + 1,
        "HARNESS_BROKEN: the hit-count technique did not see the control's own hit"
    );
    Ok(())
}

#[test]
fn public_missing_or_wrong_token_is_refused() -> Result<()> {
    ensure_control_plane()?;
    let pr = principal("missing_or_wrong_token_is_refused");
    let ring = shared_ring();
    let url = broker_url(&format!("/{PROBE_ENTRY}/api.acme.test:{PORT}/get"));
    let none = run_probe("tok-none", &url, None)?;
    ensure!(none.status == 401, "no token: expected 401, got {} ({})", none.status, none.body);
    let wrong = run_probe("tok-wrong", &url, Some(&token(ring, &pr, &["range-probe"])?))?;
    ensure!(wrong.status == 403, "a token for another entry: expected 403, got {} ({})", wrong.status, wrong.body);
    ensure!(wrong.body.trim() == "credential not authorized", "{}", wrong.body);
    // Control: the right token succeeds against the very same URL.
    let ok = run_probe("tok-ok", &url, Some(&token(ring, &pr, &[PROBE_ENTRY])?))?;
    ensure!(ok.status == 200, "control: expected 200, got {} ({})", ok.status, ok.body);
    Ok(())
}

#[test]
fn public_certificate_name_mismatch_is_refused() -> Result<()> {
    ensure_control_plane()?;
    let pr = principal("certificate_name_mismatch_is_refused");
    let ring = shared_ring();
    let tok = token(ring, &pr, &[PROBE_ENTRY])?;
    // bad.pub.acme.test is admitted by the *.pub.acme.test glob and resolves to the fixture, but is not in the leaf's SANs.
    let tail = format!("host=bad.pub.acme.test port={PORT} decision=error status=- reason=tls_failed");
    let before = count_lines(&pr, PROBE_ENTRY, &tail)?;
    let p = run_probe("badcert", &broker_url(&format!("/{PROBE_ENTRY}/bad.pub.acme.test:{PORT}/get")), Some(&tok))?;
    ensure!(p.status == 502 && p.body.trim() == "upstream request failed", "expected 502 upstream request failed, got {} ({})", p.status, p.body);
    expect_new_line(&pr, PROBE_ENTRY, &tail, before)?;
    // Control: x.pub.acme.test on the same entry, same fixture, a name the certificate covers.
    let ok = run_probe("badcert-ctl", &broker_url(&format!("/{PROBE_ENTRY}/x.pub.acme.test:{PORT}/get")), Some(&tok))?;
    ensure!(ok.status == 200, "control: expected 200, got {} ({})", ok.status, ok.body);
    Ok(())
}

#[test]
fn public_audit_line_in_broker_logs_has_no_path_or_query() -> Result<()> {
    ensure_control_plane()?;
    let pr = principal("audit_line_in_broker_logs_has_no_path_or_query");
    let ring = shared_ring();
    let tok = token(ring, &pr, &[PROBE_ENTRY])?;
    let secret_segment = format!("secret-segment-{}", std::process::id());
    let secret_query = format!("s3cretq-{}", std::process::id());
    let tail = format!("host=api.acme.test port={PORT} decision=allowed status=200 reason=-");
    let before = count_lines(&pr, PROBE_ENTRY, &tail)?;
    let p = run_probe(
        "leak",
        &broker_url(&format!("/{PROBE_ENTRY}/api.acme.test:{PORT}/anything/{secret_segment}?token={secret_query}")),
        Some(&tok),
    )?;
    ensure!(p.status == 200, "expected 200, got {} ({})", p.status, p.body);
    expect_new_line(&pr, PROBE_ENTRY, &tail, before)?;
    let logs = support::strip_ansi_codes(&deployment_logs("broker")?);
    for needle in [&secret_segment, &secret_query] {
        ensure!(!logs.contains(needle.as_str()), "{needle} leaked into the broker log");
    }
    // Control: the log does hold the audit line (an absent needle in an empty log would prove nothing).
    ensure!(logs.lines().any(|l| line_matches(l, &pr, PROBE_ENTRY, &tail)), "no kind=public line in the broker log");
    Ok(())
}

#[test]
fn public_any_public_warns_at_startup() -> Result<()> {
    ensure_control_plane()?;
    // The startup lines are only in `kubectl logs` while the pod's log has not rotated: poll to a deadline (a mid-rollout
    // read can also hit a terminating pod), and say so when it fails.
    let deadline = Instant::now() + Duration::from_secs(30);
    let logs = loop {
        let logs = support::strip_ansi_codes(&deployment_logs("broker")?);
        if logs.contains("WARN public entry 'public-open' has any_public=true") {
            break logs;
        }
        ensure!(
            Instant::now() < deadline,
            "the broker log has no any_public WARN for public-open (the log may have rotated, or the broker was not restarted \
             after the catalog apply: restart it)"
        );
        std::thread::sleep(Duration::from_secs(2));
    };
    // Control: a hosts entry is announced but does not warn.
    ensure!(logs.contains("accepted public entry 'public-probe' hosts=[\"api.acme.test\", \"*.pub.acme.test\"]"), "no accepted line for public-probe");
    if logs.contains("WARN public entry 'public-probe'") {
        bail!("public-probe sets hosts, it must not warn");
    }
    Ok(())
}

/// Non-cluster: the Job's `sh -c` argument is exactly the raw script the standing-pod exec path sends.
#[test]
fn job_script_equals_the_exec_script() {
    let url = "http://b:8443/x?a=1";
    let m: serde_yaml::Value = serde_yaml::from_str(&probe_manifest("n", url, Some("tok"))).unwrap();
    assert_eq!(m["spec"]["template"]["spec"]["containers"][0]["command"][2].as_str().unwrap(), probe_script(url, Some("tok")));
}

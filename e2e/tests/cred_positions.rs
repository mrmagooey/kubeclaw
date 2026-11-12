//! Credential positions on static catalog entries (docs/specs/2026-10-21-v2-credential-positions.md): the broker places the
//! secret as a query parameter, a JSON body member or a named raw-value header, replacing whatever the caller sent there.
mod support;
use anyhow::{ensure, Result};
use support::{ensure_control_plane, kubectl, kubectl_apply};

const REAL_SECRET: &str = "upstream-secret-abc123"; // broker-credentials/demo-secret-token (e2e/cluster-up.sh)
const BROKER: &str = "http://broker.kubeclaw-e2e.svc.cluster.local:8443";

fn probe_job(name: &str, token_secret: &str) -> String {
    // One curl per position; each response is bracketed by markers so the test can split the log.
    let script = format!(
        r#"T=$(cat /var/run/kubeclaw/token)
echo QUERY_BEGIN; curl -s -H "x-kubeclaw-token: $T" "{b}/echo-pos-query/anything?keep=1&API_KEY=attacker&api%5Fkey=attacker2;api_key=attacker3"; echo; echo QUERY_END
echo JSON_BEGIN; curl -s -H "x-kubeclaw-token: $T" -H 'content-type: application/json' -d '{{"keep":1,"api_key":"attacker"}}' "{b}/echo-pos-json/anything"; echo; echo JSON_END
echo HEADER_BEGIN; curl -s -H "x-kubeclaw-token: $T" -H 'X-Subscription-Token: attacker' "{b}/echo-pos-header/anything"; echo; echo HEADER_END
echo BAD_BEGIN; curl -s -o /dev/null -w '%{{http_code}}' -H "x-kubeclaw-token: $T" -H 'content-type: text/plain' -d 'x' "{b}/echo-pos-json/anything"; echo; echo BAD_END"#,
        b = BROKER
    );
    format!(
        r#"apiVersion: batch/v1
kind: Job
metadata:
  name: {name}
  namespace: kubeclaw-e2e
  labels: {{ kubeclaw.io/workload: "true" }}
spec:
  backoffLimit: 0
  activeDeadlineSeconds: 90
  ttlSecondsAfterFinished: 300
  template:
    metadata:
      labels: {{ kubeclaw.io/workload: "true" }}
    spec:
      restartPolicy: Never
      automountServiceAccountToken: false
      dnsPolicy: "None"
      dnsConfig: {{ nameservers: ["10.96.0.53"] }}
      containers:
        - name: probe
          image: curlimages/curl:8.10.1
          command: ["/bin/sh", "-c"]
          args:
            - |
{script_indented}
          volumeMounts: [ {{ name: token, mountPath: /var/run/kubeclaw, readOnly: true }} ]
      volumes: [ {{ name: token, secret: {{ secretName: {token_secret} }} }} ]
"#,
        script_indented = script.lines().map(|l| format!("              {l}")).collect::<Vec<_>>().join("\n"),
    )
}

fn between<'a>(logs: &'a str, tag: &str) -> &'a str {
    let a = logs.find(&format!("{tag}_BEGIN")).unwrap_or_else(|| panic!("{tag}_BEGIN missing in: {logs}"));
    let b = logs.find(&format!("{tag}_END")).unwrap_or_else(|| panic!("{tag}_END missing in: {logs}"));
    logs[a + tag.len() + 6..b].trim() // len("<TAG>_BEGIN") = tag.len() + 6
}

/// Deletes the probe Job and token Secret (the Secret holds a minted token); runs on success and failure via `Cleanup`.
fn cleanup() {
    let _ = kubectl(&["-n", "kubeclaw-e2e", "delete", "job", "cred-positions", "--ignore-not-found", "--wait=true"]);
    let _ = kubectl(&["-n", "kubeclaw-e2e", "delete", "secret", "cred-positions-token", "--ignore-not-found"]);
}
struct Cleanup;
impl Drop for Cleanup {
    fn drop(&mut self) {
        cleanup();
    }
}

#[test]
fn catalog_positions_place_the_secret_where_declared() -> Result<()> {
    ensure_control_plane()?;
    let ring = support::shared_ring();
    let token = support::mint(ring, "cred-positions", "e2e-principal", &["echo-pos-query", "echo-pos-json", "echo-pos-header"], 120)?;
    let _cleanup = Cleanup;
    cleanup();
    support::create_binary_secret("cred-positions-token", "token", token.as_bytes())?;
    kubectl_apply(&probe_job("cred-positions", "cred-positions-token"))?;
    if let Err(e) = kubectl(&["-n", "kubeclaw-e2e", "wait", "--for=condition=complete", "job/cred-positions", "--timeout=120s"]) {
        let logs = kubectl(&["-n", "kubeclaw-e2e", "logs", "job/cred-positions"]).unwrap_or_else(|e| format!("<no logs: {e:#}>"));
        let desc = kubectl(&["-n", "kubeclaw-e2e", "describe", "job/cred-positions"]).unwrap_or_else(|e| format!("<no describe: {e:#}>"));
        anyhow::bail!("probe Job did not complete: {e:#}\n--- logs ---\n{logs}\n--- describe ---\n{desc}");
    }
    let logs = kubectl(&["-n", "kubeclaw-e2e", "logs", "job/cred-positions"])?;

    let q: serde_json::Value = serde_json::from_str(between(&logs, "QUERY"))?;
    ensure!(q["args"]["api_key"] == serde_json::json!([REAL_SECRET]), "exactly one api_key, the broker's: {q}");
    ensure!(q["args"]["keep"] == serde_json::json!(["1"]), "the other pair survives: {q}");
    ensure!(!q.to_string().contains("attacker"), "no caller value reached the upstream: {q}");

    let j: serde_json::Value = serde_json::from_str(between(&logs, "JSON"))?;
    ensure!(j["json"] == serde_json::json!({"keep": 1, "api_key": REAL_SECRET}), "{j}");
    ensure!(!j.to_string().contains("attacker"), "{j}");

    let h: serde_json::Value = serde_json::from_str(between(&logs, "HEADER"))?;
    ensure!(h["headers"]["X-Subscription-Token"] == serde_json::json!([REAL_SECRET]), "raw value, no Bearer: {h}");
    ensure!(!h.to_string().contains("attacker"), "{h}");
    ensure!(h["headers"].get("Authorization").is_none(), "Authorization is not stamped by a named-header entry: {h}");

    ensure!(between(&logs, "BAD") == "400", "a text/plain body on a json_body entry is refused with 400: {logs}");

    // No broker-log absence check: the static proxy path logs nothing per request (no tracing/println in proxy.rs), so such a
    // check would be vacuous. The secret never leaving the broker is covered by the workload only ever holding the token.
    Ok(())
}

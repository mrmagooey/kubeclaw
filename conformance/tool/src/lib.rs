use anyhow::Context;
use kubeclaw_proto::{validate, SchemaError, SchemaKind};
use serde_json::Value;
use std::os::unix::fs::PermissionsExt;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::time::timeout;

#[derive(Debug, Clone)]
pub struct ToolRunRequest {
    pub image: String,
    pub invocation: Value,
    pub token: Option<String>,
    pub timeout: Duration,
}

#[derive(Debug)]
pub enum ToolOutcome {
    Conformant(Value),
    SchemaViolation(SchemaError),
    ToolError { exit_code: i32, stderr_tail: String },
    Timeout,
}

/// Keep only the last `max_lines` lines. A misbehaving tool image can log
/// forever; the model only ever sees a bounded stderr tail (spec §6.2), so
/// the harness reports the same bounded tail rather than the full stream.
fn tail(s: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = s.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
}

pub async fn run_tool(req: &ToolRunRequest) -> anyhow::Result<ToolOutcome> {
    let container_name = format!("kubeclaw-conformance-{}", uuid::Uuid::new_v4());

    // The capability token is a FILE inside the container (§6.2), never an
    // env var. The harness stages it on the host and bind-mounts it
    // read-only; passing no token mounts nothing, so a tool reading the env
    // instead of the file would silently "work" here and that's exactly
    // the bug this is meant to catch.
    let token_file = match &req.token {
        Some(value) => {
            let f = tempfile::NamedTempFile::new().context("creating token temp file")?;
            tokio::fs::write(f.path(), value)
                .await
                .context("writing token temp file")?;
            // ponytail: world-readable, not matched-UID. NamedTempFile
            // defaults to 0600 (owner-only), but the tool container runs
            // as an arbitrary non-root UID (e.g. distroless `nonroot`)
            // that isn't the host test process's UID, so it can't read an
            // 0600 bind-mount. The token here is a short-lived synthetic
            // test value in a private temp dir, not a production secret —
            // M2 mounts real tokens as a Secret volume with proper
            // ownership instead.
            tokio::fs::set_permissions(f.path(), std::fs::Permissions::from_mode(0o644))
                .await
                .context("relaxing token temp file permissions")?;
            Some(f)
        }
        None => None,
    };

    let mut cmd = Command::new("docker");
    cmd.arg("run")
        .arg("-i")
        .arg("--rm")
        .arg("--name")
        .arg(&container_name)
        // ponytail: full host network, not the production broker-only
        // NetworkPolicy. NetworkPolicy enforcement IS covered in M1 — by the
        // cluster e2e suite in Tasks 15-16, which runs this same image as a
        // real Job under the real policy. This Docker harness tests the
        // *contract*, not the isolation, so host networking is what lets a
        // container reach a loopback mock server a test stood up.
        .arg("--network")
        .arg("host");

    if let Some(f) = &token_file {
        cmd.arg("-v")
            .arg(format!("{}:/var/run/kubeclaw/token:ro", f.path().display()));
    }

    // Forward the harness process's own environment, so a caller can set
    // e.g. HTTP_GET_BASE_URL before calling run_tool — standing in for the
    // catalog-driven env injection the M2 coordinator will do via the Job
    // spec's `base_url_envs`.
    for (k, v) in std::env::vars() {
        cmd.arg("-e").arg(format!("{k}={v}"));
    }

    cmd.arg(&req.image);
    cmd.stdin(Stdio::piped());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());

    let mut child = cmd.spawn().context("spawning docker run")?;
    let mut stdin = child
        .stdin
        .take()
        .context("docker run stdin was not piped")?;
    let invocation_bytes = serde_json::to_vec(&req.invocation)?;
    stdin
        .write_all(&invocation_bytes)
        .await
        .context("writing invocation to tool stdin")?;
    drop(stdin);

    let waited = timeout(req.timeout, child.wait_with_output()).await;

    let output = match waited {
        Ok(res) => res.context("waiting for docker run")?,
        Err(_) => {
            // Killing the local `docker` CLI process only detaches from the
            // container — the daemon keeps it running. `docker kill` is what
            // actually stops it, and combined with --rm, cleans it up.
            let _ = Command::new("docker")
                .arg("kill")
                .arg(&container_name)
                .output()
                .await;
            return Ok(ToolOutcome::Timeout);
        }
    };

    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let stderr_tail = tail(&stderr, 50);
    let exit_code = output.status.code().unwrap_or(-1);

    if !output.status.success() {
        return Ok(ToolOutcome::ToolError {
            exit_code,
            stderr_tail,
        });
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let value: Value = match serde_json::from_str(stdout.trim()) {
        Ok(v) => v,
        // Non-JSON on stdout is a tool error carrying the stderr tail even
        // when the process itself exited 0 (spec §6.2) — a well-behaved
        // exit code doesn't excuse garbage output.
        Err(_) => {
            return Ok(ToolOutcome::ToolError {
                exit_code: 0,
                stderr_tail,
            })
        }
    };

    match validate(SchemaKind::ToolResult, &value) {
        Ok(()) => Ok(ToolOutcome::Conformant(value)),
        Err(e) => Ok(ToolOutcome::SchemaViolation(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tail_keeps_only_the_last_n_lines_in_order() {
        let log = "line1\nline2\nline3\nline4\nline5";
        assert_eq!(tail(log, 2), "line4\nline5");
    }

    #[test]
    fn tail_returns_everything_when_shorter_than_the_limit() {
        assert_eq!(tail("a\nb", 10), "a\nb");
    }
}

use anyhow::Context;
use kubeclaw_proto::{validate, SchemaError, SchemaKind};
use serde_json::Value;
use std::os::unix::fs::PermissionsExt;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::Mutex as AsyncMutex;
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
    Timeout { stderr_tail: String },
}

/// Env vars forwarded into the container, by name suffix. The credential
/// catalog injects base URLs via `base_url_envs` (spec §5.1) using names
/// like `HTTP_GET_BASE_URL`, and `user_services` tools get `KUBECLAW_SERVICE_URL`
/// (secret-backends spec §5.1) — these are the only categories of host env var a
/// tool image is ever meant to see. Forwarding the harness process's whole
/// environment (an earlier version of this file did) reintroduces exactly
/// the leak vector the §6.2 token-as-file rule exists to prevent: it would
/// put every host env var, secrets included, on the `docker run` argv,
/// visible via `ps` and `/proc/<pid>/cmdline` for the run's duration.
const FORWARDED_ENV_SUFFIXES: &[&str] = &["_BASE_URL", "_SERVICE_URL"];

/// Keep only the last `max_lines` lines. A misbehaving tool image can log
/// forever; the model only ever sees a bounded stderr tail (spec §6.2), so
/// the harness reports the same bounded tail rather than the full stream.
fn tail(s: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = s.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
}

/// Read `pipe` to EOF in small chunks, appending each chunk to `buf` as it
/// arrives (not just at EOF). This is what lets a caller that races this
/// task against a timeout see whatever was written *before* the deadline —
/// `read_to_end` would only populate `buf` after the process exits, which
/// is exactly what a hung/killed process never does.
async fn drain_into(mut pipe: impl tokio::io::AsyncRead + Unpin, buf: Arc<AsyncMutex<Vec<u8>>>) {
    let mut chunk = [0u8; 4096];
    loop {
        match pipe.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => buf.lock().await.extend_from_slice(&chunk[..n]),
        }
    }
}

pub async fn run_tool(req: &ToolRunRequest) -> anyhow::Result<ToolOutcome> {
    let container_name = format!("kubeclaw-conformance-{}", uuid::Uuid::new_v4());

    // The capability token is a FILE inside the container (§6.2), never an
    // env var. The harness stages it on the host and bind-mounts it
    // read-only; passing no token mounts nothing, so a tool reading the env
    // instead of the file would silently "work" here and that's exactly
    // the bug this is meant to catch.
    let token_dir = match &req.token {
        Some(value) => {
            let dir = tempfile::tempdir().context("creating token temp dir")?;
            // `tempfile::tempdir()` only inherits the process umask, it does
            // NOT force 0700 — verified empirically on this host (umask 002
            // yields 0775, group- and other-traversable). Set it explicitly
            // so the directory is actually private regardless of umask,
            // rather than asserting a property that doesn't hold by default.
            tokio::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
                .await
                .context("restricting token temp dir permissions")?;
            let token_path = dir.path().join("token");
            tokio::fs::write(&token_path, value)
                .await
                .context("writing token temp file")?;
            // The file itself stays 0644 (not matched-UID): the tool
            // container runs as an arbitrary non-root UID (e.g. distroless
            // `nonroot`) that isn't the host test process's UID, so it can't
            // read an 0600 bind-mount. The Docker daemon runs as root and
            // resolves the bind mount regardless of the file's own bits;
            // it's the 0700 parent directory above that keeps other host
            // users from traversing in to read it — the file's own 0644
            // only matters once inside the container's mount namespace.
            tokio::fs::set_permissions(&token_path, std::fs::Permissions::from_mode(0o644))
                .await
                .context("relaxing token temp file permissions")?;
            Some(dir)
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

    if let Some(dir) = &token_dir {
        let token_path = dir.path().join("token");
        cmd.arg("-v").arg(format!(
            "{}:/var/run/kubeclaw/token:ro",
            token_path.display()
        ));
    }

    // Forward only the env vars a catalog entry's `base_url_envs` would set
    // (e.g. HTTP_GET_BASE_URL) — standing in for the catalog-driven env
    // injection the M2 coordinator will do via the Job spec. Anything else
    // in the harness process's own environment stays out of the container
    // and off the `docker run` argv.
    for (k, v) in std::env::vars() {
        if FORWARDED_ENV_SUFFIXES
            .iter()
            .any(|suffix| k.ends_with(suffix))
        {
            cmd.arg("-e").arg(format!("{k}={v}"));
        }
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
    let stdout_pipe = child
        .stdout
        .take()
        .context("docker run stdout was not piped")?;
    let stderr_pipe = child
        .stderr
        .take()
        .context("docker run stderr was not piped")?;

    let invocation_bytes = serde_json::to_vec(&req.invocation)?;
    stdin
        .write_all(&invocation_bytes)
        .await
        .context("writing invocation to tool stdin")?;
    drop(stdin);

    // Drain stdout/stderr concurrently in small chunks rather than waiting
    // for the process to exit: a killed-on-timeout container never produces
    // an EOF-terminated `wait_with_output()`, so that approach would always
    // report an empty stderr on timeout. Draining incrementally means
    // whatever the container wrote *before* the deadline is already
    // captured when the timeout fires.
    let stdout_buf: Arc<AsyncMutex<Vec<u8>>> = Arc::new(AsyncMutex::new(Vec::new()));
    let stderr_buf: Arc<AsyncMutex<Vec<u8>>> = Arc::new(AsyncMutex::new(Vec::new()));
    let stdout_task = tokio::spawn(drain_into(stdout_pipe, stdout_buf.clone()));
    let stderr_task = tokio::spawn(drain_into(stderr_pipe, stderr_buf.clone()));

    let waited = timeout(req.timeout, child.wait()).await;

    let status = match waited {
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
            let captured = stderr_buf.lock().await;
            let stderr_tail = tail(&String::from_utf8_lossy(&captured), 50);
            return Ok(ToolOutcome::Timeout { stderr_tail });
        }
    };

    // The process exited within the deadline, so its stdio pipes have (or
    // will imminently) hit EOF — join the drain tasks to get the full
    // output rather than whatever had been read at the moment `wait()`
    // resolved.
    let _ = stdout_task.await;
    let _ = stderr_task.await;

    let stderr_bytes = stderr_buf.lock().await;
    let stderr = String::from_utf8_lossy(&stderr_bytes).to_string();
    let stderr_tail = tail(&stderr, 50);
    let exit_code = status.code().unwrap_or(-1);

    if !status.success() {
        return Ok(ToolOutcome::ToolError {
            exit_code,
            stderr_tail,
        });
    }

    let stdout_bytes = stdout_buf.lock().await;
    let stdout = String::from_utf8_lossy(&stdout_bytes);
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

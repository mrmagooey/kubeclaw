//! Real-binary helper: spawns `kubeclaw-coordinator` in `KUBECLAW_JOB_RUNNER=none` mode with a private catalog, keyring and port set.
//! A copy of the `startup_modes.rs` launcher (that suite stays untouched). Every spawned process is killed on drop, panics included.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, ExitStatus};
use std::time::{Duration, Instant};

pub fn free_addr() -> String {
    free_addrs::<1>().remove(0)
}

/// `N` distinct free addresses: every listener is held until all are chosen, so one call never returns a port twice.
pub fn free_addrs<const N: usize>() -> Vec<String> {
    let held: Vec<std::net::TcpListener> = (0..N)
        .map(|_| std::net::TcpListener::bind("127.0.0.1:0").unwrap())
        .collect();
    held.iter()
        .map(|l| format!("127.0.0.1:{}", l.local_addr().unwrap().port()))
        .collect()
}

/// A running (or exited) coordinator process and the addresses it was told to bind.
pub struct Coordinator {
    pub child: Child,
    pub grpc: String,
    /// The blob port: the probe port (`/healthz`, `/readyz`).
    pub blob: String,
    pub admin: String,
    pub gateway: String,
    pub metrics: String,
    pub stderr_path: std::path::PathBuf,
    /// The keyring file's content: pass it to [`Coordinator::launch_sharing`] to start a replica that verifies this one's tokens.
    pub keyring_json: String,
    /// What the process was launched with, to start it again on other addresses when a bind loses a race (see `wait_ready`).
    db_url: String,
    extra_env: Vec<(String, String)>,
    _dir: tempfile::TempDir,
}

/// How many times `wait_ready` starts a process again after it lost the race for one of its ports.
const BIND_RETRIES: usize = 4;

impl Drop for Coordinator {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Coordinator {
    /// Starts the binary without waiting for it, with the test hooks on (`KUBECLAW_UNSTABLE_TEST_HOOKS=1`). `extra_env` is applied last, so it can override.
    pub fn launch(db_url: &str, extra_env: &[(&str, &str)]) -> Coordinator {
        let ring = kubeclaw_broker::KeyRing::generate("k1").to_json().unwrap();
        Self::launch_sharing(db_url, extra_env, &ring)
    }

    /// [`Self::launch`] with a given keyring (the `keyring_json` of another replica), so the replicas verify each other's tokens.
    pub fn launch_sharing(
        db_url: &str,
        extra_env: &[(&str, &str)],
        keyring_json: &str,
    ) -> Coordinator {
        let dir = tempfile::tempdir().unwrap();
        let catalog = dir.path().join("catalog.json");
        std::fs::write(&catalog, r#"{"entries":[]}"#).unwrap();
        let keyring = dir.path().join("keyring.json");
        std::fs::write(&keyring, keyring_json).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&keyring, std::fs::Permissions::from_mode(0o400)).unwrap();
        }
        let [grpc, blob, admin, gateway, metrics]: [String; 5] =
            free_addrs::<5>().try_into().unwrap();
        let stderr_path = dir.path().join("coordinator.stderr");
        let stderr_file = std::fs::File::create(&stderr_path).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_kubeclaw-coordinator"))
            .env_clear()
            .env("HOME", dir.path())
            .env("KUBECLAW_JOB_RUNNER", "none")
            .env("KUBECLAW_UNSTABLE_TEST_HOOKS", "1")
            .env("KUBECLAW_DATABASE_URL", db_url)
            .env("KUBECLAW_CATALOG_PATH", &catalog)
            .env("KUBECLAW_KEYRING_PATH", &keyring)
            .env(
                "KUBECLAW_BROKER_ANTHROPIC_BASE_URL",
                "http://127.0.0.1:9/anthropic",
            )
            .env("KUBECLAW_GRPC_BIND", &grpc)
            .env("KUBECLAW_BLOB_BIND", &blob)
            .env("KUBECLAW_ADMIN_BIND", &admin)
            .env("KUBECLAW_GATEWAY_BIND", &gateway)
            .env("KUBECLAW_METRICS_BIND", &metrics)
            .envs(extra_env.iter().copied())
            .stdout(stderr_file.try_clone().unwrap())
            .stderr(stderr_file)
            .spawn()
            .expect("spawn kubeclaw-coordinator");
        Coordinator {
            child,
            grpc,
            blob,
            admin,
            gateway,
            metrics,
            stderr_path,
            keyring_json: keyring_json.to_string(),
            db_url: db_url.to_string(),
            extra_env: extra_env
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            _dir: dir,
        }
    }

    /// Replaces the exited process with a new one on freshly chosen addresses, same environment and keyring.
    fn relaunch(&mut self) {
        let env: Vec<(&str, &str)> = self
            .extra_env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let fresh = Self::launch_sharing(&self.db_url, &env, &self.keyring_json);
        *self = fresh;
    }

    /// Starts an active-mode replica (the mode variable and the pod IP).
    pub fn launch_active(db_url: &str) -> Coordinator {
        Self::launch(
            db_url,
            &[
                ("KUBECLAW_COORDINATOR_MODE", "active"),
                ("KUBECLAW_POD_IP", "127.0.0.1"),
            ],
        )
    }

    /// Starts an active-mode replica with extra environment (applied last).
    pub fn launch_active_with(db_url: &str, extra_env: &[(&str, &str)]) -> Coordinator {
        let mut env = vec![
            ("KUBECLAW_COORDINATOR_MODE", "active"),
            ("KUBECLAW_POD_IP", "127.0.0.1"),
        ];
        env.extend_from_slice(extra_env);
        Self::launch(db_url, &env)
    }

    /// An active-mode replica with extra environment and a shared keyring.
    pub fn launch_active_sharing(
        db_url: &str,
        extra_env: &[(&str, &str)],
        keyring_json: &str,
    ) -> Coordinator {
        let mut env = vec![
            ("KUBECLAW_COORDINATOR_MODE", "active"),
            ("KUBECLAW_POD_IP", "127.0.0.1"),
        ];
        env.extend_from_slice(extra_env);
        Self::launch_sharing(db_url, &env, keyring_json)
    }

    pub fn log(&self) -> String {
        std::fs::read_to_string(&self.stderr_path).unwrap_or_default()
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// The exit status when the process has exited.
    pub fn exited(&mut self) -> Option<ExitStatus> {
        self.child.try_wait().unwrap()
    }

    /// Waits for the exit, polling; panics (with the log) on `timeout`.
    pub fn wait_exit(&mut self, timeout: Duration) -> ExitStatus {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(st) = self.exited() {
                return st;
            }
            assert!(
                Instant::now() < deadline,
                "coordinator did not exit within {timeout:?}\n{}",
                self.log()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Sends SIGTERM (through `kill`, no libc dependency).
    pub fn sigterm(&self) {
        let st = Command::new("kill")
            .args(["-TERM", &self.pid().to_string()])
            .status()
            .unwrap();
        assert!(st.success());
    }

    /// SIGKILL and reap: the process dies at once, without a shutdown path.
    pub fn kill9(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    /// Freezes the process (SIGSTOP, through `kill`).
    pub fn sigstop(&self) {
        self.signal("-STOP");
    }

    /// Thaws a frozen process (SIGCONT).
    pub fn sigcont(&self) {
        self.signal("-CONT");
    }

    fn signal(&self, sig: &str) {
        let st = Command::new("kill")
            .args([sig, &self.pid().to_string()])
            .status()
            .unwrap();
        assert!(st.success());
    }

    /// Polls `/readyz` on the blob address until 200; panics if the process exits first or on `timeout`.
    ///
    /// The addresses come from [`free_addrs`], which can only release them before the process binds them, so another process of the
    /// run (a peer replica's outbound connection takes ephemeral ports of the same range) can take one in between. A process that
    /// exits because a bind found its address in use is started again on new addresses (the addresses of `self` change, so a caller
    /// reads them after this returns); any other early exit is a failure.
    pub fn wait_ready(&mut self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        let mut retries = 0;
        loop {
            if let Some(st) = self.exited() {
                // The last non-empty line first: a CI annotation keeps only the start of a message, and the cause is at the end of
                // the log. A bind failure is the process's last words, so only that line enables a retry.
                let log = self.log();
                let last = log
                    .lines()
                    .rev()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("(empty log)")
                    .to_string();
                if !st.success()
                    && retries < BIND_RETRIES
                    && last.contains("Address already in use")
                {
                    retries += 1;
                    eprintln!("coordinator lost a port race ({st}); starting it again (attempt {retries})\n{log}");
                    self.relaunch();
                    continue;
                }
                panic!("coordinator exited before ready: {st}; last log line: {last}\n{log}");
            }
            if matches!(http_get(&self.blob, "/readyz"), Some((200, _))) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "coordinator never became ready\n{}",
                self.log()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// One gauge or counter from `/metrics` (`None` when the endpoint is not up or the series is absent).
    pub fn metric(&self, name: &str) -> Option<f64> {
        let (200, body) = http_get(&self.metrics, "/metrics")? else {
            return None;
        };
        body.lines()
            .find_map(|l| l.strip_prefix(name).and_then(|r| r.strip_prefix(' ')))
            .and_then(|v| v.trim().parse().ok())
    }

    pub fn grpc_accepts(&self) -> bool {
        TcpStream::connect_timeout(&self.grpc.parse().unwrap(), Duration::from_millis(500)).is_ok()
    }
}

/// A minimal blocking `GET`: `(status, body)`, or `None` when nothing answers.
pub fn http_get(addr: &str, path: &str) -> Option<(u16, String)> {
    let mut s = TcpStream::connect_timeout(&addr.parse().ok()?, Duration::from_secs(1)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(3))).ok()?;
    s.write_all(
        format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n").as_bytes(),
    )
    .ok()?;
    let mut raw = Vec::new();
    let _ = s.read_to_end(&mut raw);
    let text = String::from_utf8_lossy(&raw).to_string();
    let status = text.split_whitespace().nth(1)?.parse().ok()?;
    let body = text.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
    Some((status, body))
}

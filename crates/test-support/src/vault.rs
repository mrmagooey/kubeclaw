//! A shared `hashicorp/vault` dev server for real-Vault integration tests (KV v2 at `secret/`,
//! root token [`ROOT_TOKEN`]). Needs a local Docker daemon (first run pulls the image); there is
//! no skip mode.
//!
//! ONE container per test binary (parallel container starts were flaky on a loaded host). It is
//! started on a dedicated thread with its own runtime that never ends, so it outlives every
//! per-test runtime. Start is retried (3 attempts). Cleanup mirrors the Postgres fixture: an
//! `atexit` hook removes it, and it carries the same pid labels so [`crate::reap_orphans`] removes
//! it after a SIGKILLed run. Callers must use their own keys / owner ids per test.

use std::sync::OnceLock;
use std::time::Duration;

use testcontainers::runners::AsyncRunner;
use testcontainers::{ContainerAsync, ImageExt};
use testcontainers_modules::hashicorp_vault::HashicorpVault;

use crate::{pid_namespace, reap_orphans, NS_LABEL, PID_LABEL};

/// The dev server's root token.
pub const ROOT_TOKEN: &str = "myroot";

static CONTAINER_ID: OnceLock<String> = OnceLock::new();
static ADDR: OnceLock<String> = OnceLock::new();

extern "C" fn remove_container_at_exit() {
    if let Some(id) = CONTAINER_ID.get() {
        let _ = std::process::Command::new("docker")
            .args(["rm", "-f", "-v", id])
            .output();
    }
}

/// The base URL (`http://127.0.0.1:<port>`) of the shared Vault dev server, starting it on first
/// use. Panics if the container cannot be started after 3 attempts.
pub fn vault_dev_addr() -> String {
    ADDR.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<Result<String, String>>();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("vault fixture runtime");
            rt.block_on(async move {
                reap_orphans();
                let mut last = String::new();
                for attempt in 1..=3 {
                    let started = HashicorpVault::default()
                        .with_label(PID_LABEL, std::process::id().to_string())
                        .with_label(NS_LABEL, pid_namespace())
                        .start()
                        .await;
                    match started {
                        Ok(c) => match c.get_host_port_ipv4(8200).await {
                            Ok(port) => {
                                let _ = CONTAINER_ID.set(c.id().to_string());
                                unsafe { libc::atexit(remove_container_at_exit) };
                                let _ = tx.send(Ok(format!("http://127.0.0.1:{port}")));
                                let _keep_alive: ContainerAsync<HashicorpVault> = c;
                                std::future::pending::<()>().await;
                            }
                            Err(e) => last = format!("attempt {attempt}: port lookup: {e}"),
                        },
                        Err(e) => last = format!("attempt {attempt}: {e}"),
                    }
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
                let _ = tx.send(Err(last));
            });
        });
        rx.recv()
            .expect("vault fixture thread")
            .expect("starting the Vault dev container (needs a local Docker daemon)")
    })
    .clone()
}

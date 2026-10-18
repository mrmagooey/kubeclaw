#![allow(dead_code)]
use kubeclaw_conformance_capability::SharedRing;
use std::{
    path::PathBuf,
    process::Stdio,
    sync::{Arc, Mutex},
};
use tokio::process::{Child, Command};

pub fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

pub fn new_ring() -> SharedRing {
    Arc::new(Mutex::new(kubeclaw_broker::KeyRing::generate("conformance-1")))
}

/// Builds capability-echo (another package's bin: CARGO_BIN_EXE_* does not cover it; same pattern as
/// conformance/channel/tests/reference_adapter.rs, honouring CARGO_TARGET_DIR) and returns its path.
pub fn echo_binary() -> PathBuf {
    let status = std::process::Command::new(env!("CARGO"))
        .args(["build", "-p", "capability-echo"])
        .status()
        .expect("cargo build");
    assert!(status.success(), "building capability-echo failed");
    let mut p = match std::env::var_os("CARGO_TARGET_DIR") {
        Some(d) => PathBuf::from(d),
        None => {
            let mut r = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
            r.pop();
            r.pop();
            r.push("target");
            r
        }
    };
    p.push("debug/capability-echo");
    assert!(p.exists(), "expected capability-echo at {p:?}");
    p
}

/// capability-echo named `echo`, verifying against `http://127.0.0.1:<keys_port>/keys`, serving /mcp on the returned port.
pub fn spawn_echo(keys_port: u16) -> (Child, u16) {
    let port = free_port();
    let child = Command::new(echo_binary())
        .env("KUBECLAW_BROKER_URL", format!("http://127.0.0.1:{keys_port}"))
        .env("KUBECLAW_CAPABILITY_NAME", "echo")
        .env("KUBECLAW_HTTP_BIND", format!("127.0.0.1:{port}"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn capability-echo");
    (child, port)
}

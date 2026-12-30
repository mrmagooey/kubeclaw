#![allow(dead_code)]
use kubeclaw_conformance_capability::SharedRing;
use std::{
    path::PathBuf,
    process::Stdio,
    sync::{Arc, Mutex},
};
use tokio::process::{Child, Command};

/// A loopback port held for a child process to bind, for as long as this value lives.
///
/// Binding port 0 and closing the socket before the child binds (a plain `free_port()`) is a race: the kernel may hand
/// the same port to a parallel test, or use it as the source port of an outgoing connection, before the child binds it.
/// A child that cannot bind exits, and its test then talks to whichever process does listen there: the other test's
/// capability verifies with the other test's keys and refuses every token (`InvalidSignature`).
///
/// This socket is bound with SO_REUSEADDR and never listens. Linux then keeps the port out of every automatic choice
/// (`bind` to port 0 and the source port of `connect`), while a child that binds the same address explicitly with
/// SO_REUSEADDR (tokio's and std's `TcpListener::bind` both set it) still succeeds and listens.
pub struct ReservedPort {
    pub port: u16,
    _socket: socket2::Socket,
}

pub fn reserve_port() -> ReservedPort {
    use socket2::{Domain, Socket, Type};
    let socket = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
    socket.set_reuse_address(true).unwrap();
    socket
        .bind(&std::net::SocketAddr::from(([127, 0, 0, 1], 0)).into())
        .unwrap();
    let port = socket.local_addr().unwrap().as_socket().unwrap().port();
    ReservedPort {
        port,
        _socket: socket,
    }
}

pub fn new_ring() -> SharedRing {
    Arc::new(Mutex::new(kubeclaw_capability_sdk::KeyRing::generate(
        "conformance-1",
    )))
}

/// Builds capability-echo ONCE per test binary, into its own target dir (`<base>/conformance-echo`).
/// The nested `cargo build -p capability-echo` resolves a different feature set from the test build, so
/// sharing the main target dir makes the two thrash each other (a ~28 s rebuild per test binary).
/// CARGO_BIN_EXE_* does not cover another package's bin; `<base>` honours CARGO_TARGET_DIR as in
/// conformance/channel/tests/reference_adapter.rs.
pub fn echo_binary() -> PathBuf {
    static BIN: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    BIN.get_or_init(|| {
        let mut base = match std::env::var_os("CARGO_TARGET_DIR") {
            Some(d) => PathBuf::from(d),
            None => {
                let mut r = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
                r.pop();
                r.pop();
                r.push("target");
                r
            }
        };
        base.push("conformance-echo");
        let status = std::process::Command::new(env!("CARGO"))
            .args(["build", "-p", "capability-echo", "--target-dir"])
            .arg(&base)
            .status()
            .expect("cargo build");
        assert!(status.success(), "building capability-echo failed");
        let p = base.join("debug/capability-echo");
        assert!(p.exists(), "expected capability-echo at {p:?}");
        p
    })
    .clone()
}

/// A running capability-echo; the process is killed and its port released on drop.
pub struct Echo {
    pub port: u16,
    _child: Child,
    _reserved: ReservedPort,
}

/// capability-echo named `echo`, verifying against `http://127.0.0.1:<keys_port>/keys`, serving /mcp on `Echo::port`.
pub fn spawn_echo(keys_port: u16) -> Echo {
    let reserved = reserve_port();
    let port = reserved.port;
    let child = Command::new(echo_binary())
        .env(
            "KUBECLAW_BROKER_URL",
            format!("http://127.0.0.1:{keys_port}"),
        )
        .env("KUBECLAW_CAPABILITY_NAME", "echo")
        .env("KUBECLAW_HTTP_BIND", format!("127.0.0.1:{port}"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn capability-echo");
    Echo {
        port,
        _child: child,
        _reserved: reserved,
    }
}

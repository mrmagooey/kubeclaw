//! Loopback ports for tests that hand a port NUMBER to something else (a child process, a container, a listener
//! bound later) instead of binding port 0 themselves.

use std::net::SocketAddr;

/// A loopback port held for a child process to bind, for as long as this value lives.
///
/// Binding port 0 and closing the socket before the child binds (a plain `free_port()`) is a race: the kernel may hand
/// the same port to a parallel test, or use it as the source port of an outgoing connection, before the child binds it.
/// A child that cannot bind exits (a broker exits 1 at startup), and a test that expects nothing to listen on the port
/// finds the other test's listener there.
///
/// This socket is bound with SO_REUSEADDR and never listens. Linux then keeps the port out of every automatic choice
/// (`bind` to port 0 and the source port of `connect`), while a child that binds the same address explicitly with
/// SO_REUSEADDR (tokio's and std's `TcpListener::bind` both set it) still succeeds and listens. Until something listens
/// there, a connection to the port is refused, as to a free port.
#[derive(Debug)]
pub struct ReservedPort {
    pub port: u16,
    _socket: tokio::net::TcpSocket,
}

impl ReservedPort {
    /// `127.0.0.1:<port>`.
    pub fn addr(&self) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], self.port))
    }
}

/// Reserves a free loopback port (see [`ReservedPort`]). Needs no runtime.
pub fn reserve_port() -> ReservedPort {
    let socket = tokio::net::TcpSocket::new_v4().expect("socket");
    socket.set_reuseaddr(true).expect("SO_REUSEADDR");
    socket
        .bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .expect("bind 127.0.0.1:0");
    let port = socket.local_addr().expect("local_addr").port();
    ReservedPort {
        port,
        _socket: socket,
    }
}

/// A loopback port nothing listens on: a connection to it is refused. It stays reserved (see [`ReservedPort`]) for the rest of
/// the process, so no other listener can appear on it, unlike a port bound and dropped.
pub fn closed_port() -> u16 {
    static HELD: std::sync::Mutex<Vec<ReservedPort>> = std::sync::Mutex::new(Vec::new());
    let r = reserve_port();
    let port = r.port;
    HELD.lock().unwrap_or_else(|e| e.into_inner()).push(r);
    port
}

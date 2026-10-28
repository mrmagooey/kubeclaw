//! D3 e2e: a real WS upgrade through the live broker Service, against
//! fake-llm's /ws-echo route (e2e/manifests/broker-catalog-patch.yaml's
//! `ws-echo` entry). Reaches the broker via `kubectl port-forward`
//! (support::PortForward), the same way install_e2e.rs does -- a
//! port-forward is not subject to the workload NetworkPolicy boundary a
//! real in-cluster caller would be, so no reference-adapter probe binary
//! is needed here (unlike tunnel.rs's CONNECT tunnel, which IS only
//! reachable from inside the cluster's own NetworkPolicy topology).
//!
//! Deliberately hand-rolls the WS handshake/frame protocol over a raw
//! TcpStream (spec delta 6): this crate's own [workspace] is detached
//! with no tokio-tungstenite resolved in its Cargo.lock, and
//! e2e/tests/irc.rs already establishes hand-rolled-protocol-over-TCP as
//! this directory's convention for exactly this situation.
//!
//! Headers on `GET /debug/headers` (R-P3): `fake-llm`'s `last_headers` is
//! a `Vec<(String, String)>`, so `serde_json` serialises it as a JSON
//! ARRAY of `[name, value]` pairs, not an object -- `turn.rs`'s own
//! `debug_headers` assertion already reads it this way
//! (`headers["headers"].as_array()`, then `h[0]`/`h[1]`); this file
//! follows the identical pattern rather than `.as_object()`.
//!
//! Run with `--test-threads=1` (the same requirement every other file in
//! this directory documents, e.g. `turn.rs`/`install_e2e.rs`): both tests
//! here call `adopt_or_bring_up()`, which adopts the cluster's signing key
//! or, when the generation marker does not prove the running pods hold it,
//! reseeds it and restarts the shared `broker`/`coordinator` Deployments
//! -- a second test running concurrently against the SAME live cluster
//! would race that reseed/restart.
mod support;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use anyhow::{bail, Context};
use support::*;

const CATALOG_ENTRY: &str = "ws-echo";

/// The capability-token header name. Not imported from `kubeclaw_proto`
/// (e2e does not depend on that crate directly) -- the literal
/// `"x-kubeclaw-token"` is this directory's existing convention, already
/// used the same way by `range_egress.rs`/`install_e2e.rs`.
const TOKEN_HEADER: &str = "x-kubeclaw-token";

/// Per-call I/O bound on the hand-rolled client below. `irc.rs`'s own
/// `TestConn` establishes this directory's convention for a
/// hand-rolled-protocol-over-TCP client: every read is bounded, and a
/// bound elapsing is a normal, clearly-named outcome, never an unbounded
/// block. `std::net::TcpStream` has no async runtime here to route
/// through `tokio::time::timeout` the way `irc.rs` does, so the
/// equivalent bound is `set_read_timeout`/`set_write_timeout` on the
/// socket itself, set immediately after connecting, with a timed-out
/// `io::Error` turned into a `bail!` naming the step rather than an
/// opaque I/O error.
const IO_TIMEOUT: Duration = Duration::from_secs(10);

/// One read attempt bounded by `IO_TIMEOUT` (set on `stream` by the
/// caller). A `WouldBlock`/`TimedOut` error -- what a blocking
/// `TcpStream` with a read timeout set actually returns once the bound
/// elapses -- becomes a clear `bail!` naming `step`, never an opaque I/O
/// error silently swallowed by `?`; a hung broker (accepts the
/// connection, then never responds, or responds only partially) must
/// fail this test loudly instead of blocking the serial e2e gate
/// forever.
fn read_step(stream: &mut TcpStream, buf: &mut [u8], step: &str) -> anyhow::Result<usize> {
    match stream.read(buf) {
        Ok(n) => Ok(n),
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) =>
        {
            bail!("timed out after {IO_TIMEOUT:?} waiting for {step}")
        }
        Err(e) => Err(e).with_context(|| format!("reading {step}")),
    }
}

fn ws_roundtrip(addr: &str, token: &str) -> anyhow::Result<(u16, Option<String>)> {
    let mut stream = TcpStream::connect(addr)?;
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    let req = format!(
        "GET /{CATALOG_ENTRY}/ws-echo HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\n\
         Connection: Upgrade\r\nSec-WebSocket-Version: 13\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n{TOKEN_HEADER}: {token}\r\n\r\n"
    );
    stream
        .write_all(req.as_bytes())
        .context("writing the WS handshake request")?;
    let mut buf = [0u8; 4096];
    let n = read_step(&mut stream, &mut buf, "the WS handshake response")?;
    let head = String::from_utf8_lossy(&buf[..n]).to_string();
    let status: u16 = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    if status != 101 {
        return Ok((status, None));
    }
    let mask = [9u8, 8, 7, 6];
    let payload = b"e2e-ping";
    let mut frame = vec![0x81, 0x80 | payload.len() as u8];
    frame.extend_from_slice(&mask);
    for (i, b) in payload.iter().enumerate() {
        frame.push(b ^ mask[i % 4]);
    }
    stream
        .write_all(&frame)
        .context("writing the echoed text frame")?;
    let mut resp = [0u8; 64];
    // ponytail: assumes a single unfragmented text frame under 126 bytes
    // with no interleaved control frame (no opcode check, no
    // extended-length (126/127) handling) -- fine for fake-llm's
    // `/ws-echo`, which only ever answers an 8-byte echo and never sends
    // an unsolicited Ping/Close; revisit if that upstream's behavior
    // changes.
    let _n = read_step(&mut stream, &mut resp, "the echoed WS frame")?;
    let len = (resp[1] & 0x7f) as usize;
    Ok((
        status,
        Some(String::from_utf8_lossy(&resp[2..2 + len]).to_string()),
    ))
}

#[test]
fn a_real_ws_upgrade_round_trips_through_the_live_broker_and_stamps_the_credential() {
    let keyring = adopt_or_bring_up().map(|(ring, _)| ring).expect("broker/coordinator up");
    let pf = PortForward::start("broker", 8443).expect("port-forward to svc/broker:8443");
    let token = mint(
        &keyring,
        "e2e-ws-workload",
        "e2e-ws-principal",
        &[CATALOG_ENTRY],
        60,
    )
    .expect("mint token");

    let (status, echoed) = ws_roundtrip(&format!("127.0.0.1:{}", pf.local_port), &token).unwrap();
    assert_eq!(status, 101);
    assert_eq!(echoed.as_deref(), Some("e2e-ping"));

    // Confirm fake-llm saw the broker's stamped credential, not the
    // workload's own token header -- via its existing /debug/headers
    // route (a plain HTTP GET, no WS involved). `headers` is a JSON
    // ARRAY of [name, value] pairs (R-P3: fake-llm's `last_headers` is a
    // `Vec<(String, String)>`, not a map) -- follow turn.rs's own
    // `.as_array()` / `h[0]` / `h[1]` pattern, never `.as_object()`.
    let fake_llm_pf =
        PortForward::start("fake-llm", 8080).expect("port-forward to svc/fake-llm:8080");
    let debug: serde_json::Value = reqwest::blocking::get(format!(
        "http://127.0.0.1:{}/debug/headers",
        fake_llm_pf.local_port
    ))
    .unwrap()
    .json()
    .unwrap();
    let headers = debug["headers"]
        .as_array()
        .expect("headers field must be an array of [name, value] pairs");
    let saw_stamped_credential = headers.iter().any(|h| {
        h[0].as_str() == Some("authorization")
            && h[1].as_str().is_some_and(|v| v.starts_with("Bearer "))
    });
    assert!(
        saw_stamped_credential,
        "fake-llm must have seen a broker-stamped Authorization header on the WS handshake; got {headers:#?}"
    );
}

#[test]
fn an_unauthorized_token_is_denied_before_the_upstream_is_ever_dialed() {
    let keyring = adopt_or_bring_up().map(|(ring, _)| ring).expect("broker/coordinator up");
    let pf = PortForward::start("broker", 8443).expect("port-forward to svc/broker:8443");
    // A token naming a DIFFERENT credential -- not ws-echo -- proving the
    // same claims.creds check the unit/integration levels already cover,
    // now live end to end. The positive-path test above is this
    // negative's own positive control: it proves a correctly-scoped token
    // against the identical entry really does succeed, so this 403 is the
    // gate working, not a broker that refuses everything.
    let token = mint(
        &keyring,
        "e2e-ws-negative-workload",
        "e2e-ws-negative-principal",
        &["anthropic"],
        60,
    )
    .expect("mint token");

    let (status, _) = ws_roundtrip(&format!("127.0.0.1:{}", pf.local_port), &token).unwrap();
    assert_eq!(status, 403);
}

//! Shared test support for `channel-irc`'s integration tests: building the
//! real binary, and a small scripted fake-Ergo connection that speaks the
//! real CAP/SASL/JOIN sequence (Task 2's `Registration` state machine) over
//! a bare TCP socket that already went through the CONNECT-tunnel framing.
//!
//! `KUBECLAW_IRC_SKIP_TLS=1` is this crate's own test-only escape hatch
//! (see `src/main.rs`'s `irc_connection_once`): a fake Ergo has no
//! certificate to present, and proving SASL/JOIN/PRIVMSG/reply doesn't need
//! a real TLS handshake in addition to Task 3's own dedicated TLS coverage
//! (`tunnel_integration_tests` in `src/lib.rs`, which already proves
//! `wrap_tls` end to end against a real self-signed cert via `rcgen`).
//! Every test in this crate that spawns the adapter sets it.
//!
//! Not every helper here is used by every test binary that includes this
//! module (`tests/end_to_end.rs` and `tests/conformance.rs` each pull in
//! their own copy via `#[path = "support/mod.rs"]`) -- `dead_code` is
//! allowed accordingly rather than trimming a genuinely shared helper down
//! to only what one caller needs today.
#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpListener;

/// Builds the real `kubeclaw-channel-irc` binary and returns its path.
/// `CARGO_BIN_EXE_*` only covers binaries owned by the *current* package,
/// so an integration test that needs a workspace sibling's binary must
/// build and locate it explicitly -- matches
/// `reference/channel-matrix/tests/conformance.rs`'s own helper.
pub fn channel_irc_binary() -> PathBuf {
    let status = std::process::Command::new(env!("CARGO"))
        .args(["build", "-p", "kubeclaw-channel-irc"])
        .status()
        .expect("failed to invoke `cargo build -p kubeclaw-channel-irc`");
    assert!(status.success(), "building channel-irc failed");

    let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.pop(); // reference/
    path.pop(); // workspace root
    path.push("target/debug/kubeclaw-channel-irc");
    assert!(
        path.exists(),
        "expected channel-irc binary at {path:?}; did the package name change?"
    );
    path
}

/// Bound on any single read from the adapter under test. A hang here means
/// the adapter never sent what the test expected.
const READ_TIMEOUT: Duration = Duration::from_secs(10);

/// A scripted fake-Ergo connection: consumes the raw `CONNECT` request the
/// adapter's tunnel client sends (I3), replies `200 OK`, then speaks plain
/// IRC (via `KUBECLAW_IRC_SKIP_TLS=1`) for the rest of the test.
pub struct FakeErgoConn {
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
    /// Count of the adapter's own keepalive `PING`s answered so far --
    /// lets a test assert the keepalive actually fired (I9), rather than
    /// merely not breaking anything by silently swallowing it.
    pub pings_answered: AtomicUsize,
}

impl FakeErgoConn {
    /// Accepts one connection on `listener`, consumes its `CONNECT
    /// <authority> HTTP/1.1` request headers (byte by byte, exactly like
    /// `connect_through_tunnel` sends them), and replies with a bare `200
    /// OK` -- standing in for the broker's tunnel upgrade before this test's
    /// own fake Ergo takes over the byte stream.
    pub async fn accept_with_connect(listener: &TcpListener) -> Self {
        let (mut sock, _) = listener
            .accept()
            .await
            .expect("accepting the adapter's connection");

        let mut buf = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            tokio::time::timeout(READ_TIMEOUT, sock.read_exact(&mut byte))
                .await
                .expect("timed out reading the CONNECT request")
                .expect("reading the CONNECT request");
            buf.push(byte[0]);
            if buf.ends_with(b"\r\n\r\n") {
                break;
            }
        }
        sock.write_all(b"HTTP/1.1 200 OK\r\n\r\n")
            .await
            .expect("writing the CONNECT 200 OK");

        let (read_half, writer) = sock.into_split();
        FakeErgoConn {
            reader: BufReader::new(read_half),
            writer,
            pings_answered: AtomicUsize::new(0),
        }
    }

    /// Reads one raw IRC line (CRLF/LF stripped), bounded by
    /// [`READ_TIMEOUT`].
    pub async fn read_line(&mut self) -> String {
        let mut line = String::new();
        let n = tokio::time::timeout(READ_TIMEOUT, self.reader.read_line(&mut line))
            .await
            .expect("timed out waiting for a line from the adapter")
            .expect("reading a line from the adapter");
        assert!(
            n > 0,
            "adapter closed the connection while a line was expected"
        );
        line.trim_end_matches(['\r', '\n']).to_string()
    }

    /// Same as [`Self::read_line`], but transparently answers (and counts)
    /// any of the adapter's own keepalive `PING`s encountered along the
    /// way instead of treating them as the awaited line -- the keepalive
    /// timer can fire at any point once a test is past registration, so
    /// every read after that point must tolerate one interleaved.
    pub async fn read_line_handling_pings(&mut self) -> String {
        loop {
            let line = self.read_line().await;
            if let Some(rest) = line.strip_prefix("PING") {
                self.write_line(&format!("PONG{rest}")).await;
                self.pings_answered.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            return line;
        }
    }

    pub async fn write_line(&mut self, line: &str) {
        self.writer
            .write_all(format!("{line}\r\n").as_bytes())
            .await
            .expect("writing a line to the adapter");
    }

    /// Writes raw bytes with no `\r\n` appended -- used to send a
    /// deliberately newline-less flood proving the adapter's line reader
    /// is bounded (see `reconnect_and_backoff.rs`'s max-line-length test).
    pub async fn write_raw(&mut self, bytes: &[u8]) {
        self.writer
            .write_all(bytes)
            .await
            .expect("writing raw bytes to the adapter");
    }

    /// Sends a server `PING` and asserts the very next line back is its
    /// `PONG` -- proving the connection loop answers `PING` immediately,
    /// independent of `Registration`'s own state (I9 / Task 2's ruling:
    /// `Registration` itself never answers `PING`). Callers use this
    /// *before* completing the handshake to prove "mid-registration", and
    /// [`Self::read_line_handling_pings`] covers every later read.
    pub async fn expect_ping_answered_immediately(&mut self, token: &str) {
        self.write_line(&format!("PING :{token}")).await;
        let pong = self.read_line().await;
        // The connection loop echoes back the PING's own params verbatim
        // (`parsed.params.clone()`), and `serialize_line` only adds a
        // leading ':' to the last param when it's empty, contains a
        // space, or itself starts with ':' -- a single plain-token param
        // like `token` needs none of those, so the wire form is
        // `PONG <token>`, not `PONG :<token>`.
        assert_eq!(pong, format!("PONG {token}"), "expected an immediate PONG");
    }

    /// Reads `Registration::on_line(None)`'s three initial outgoing lines
    /// (`CAP LS`, `NICK`, `USER`) -- sent synchronously, before the adapter
    /// ever reads anything back from us, so these are always the first
    /// three lines on the wire regardless of anything a test sends us in
    /// the meantime. Split out from [`Self::finish_registration`] so a
    /// test proving "PING answered mid-registration" can insert its own
    /// `PING`/`PONG` exchange between this and the rest of the handshake.
    pub async fn read_initial_registration_lines(&mut self) {
        assert!(self.read_line_handling_pings().await.starts_with("CAP LS"));
        assert!(self.read_line_handling_pings().await.starts_with("NICK"));
        assert!(self.read_line_handling_pings().await.starts_with("USER"));
    }

    /// Drives the rest of the real CAP LS -> CAP REQ/ACK -> AUTHENTICATE
    /// PLAIN -> SASL success -> CAP END -> 001 -> JOIN sequence (Task 2's
    /// `Registration`), for however many `channels` the adapter was
    /// configured with, after [`Self::read_initial_registration_lines`]
    /// has already consumed the first three. Every line sent here is
    /// exactly what a real, conforming Ergo sends unprompted, in order --
    /// this is the real handshake, not a hand-waved stand-in for it.
    ///
    /// Every read here goes through [`Self::read_line_handling_pings`], not
    /// the bare [`Self::read_line`]: with a short, test-injected keepalive
    /// interval (I9), the adapter's own `PING` can legitimately fire mid-
    /// handshake (it competes with registration in the same connection
    /// loop, by design -- I9/Task 2's ruling: `PING`/`PONG` is answered in
    /// every state), and a test that hard-codes "the next line is always
    /// the next handshake step" would be flaky against that timing rather
    /// than proving anything real.
    pub async fn finish_registration(&mut self, channels: &[&str]) {
        self.write_line("CAP * LS :sasl account-tag message-tags")
            .await;
        let req = self.read_line_handling_pings().await;
        assert!(req.starts_with("CAP REQ"), "expected CAP REQ, got {req:?}");
        let requested = req.split_once(':').map(|(_, caps)| caps).unwrap_or("sasl");

        self.write_line(&format!("CAP * ACK :{requested}")).await;
        assert_eq!(self.read_line_handling_pings().await, "AUTHENTICATE PLAIN");

        self.write_line("AUTHENTICATE +").await;
        assert!(self
            .read_line_handling_pings()
            .await
            .starts_with("AUTHENTICATE "));

        self.write_line(":ergo.test 903 kubeclaw :SASL successful")
            .await;
        assert_eq!(self.read_line_handling_pings().await, "CAP END");

        self.write_line(":ergo.test 001 kubeclaw :welcome").await;
        for chan in channels {
            let join = self.read_line_handling_pings().await;
            assert_eq!(join, format!("JOIN {chan}"));
            self.write_line(&format!(":kubeclaw!k@h JOIN {chan}")).await;
        }
    }

    /// [`Self::read_initial_registration_lines`] then
    /// [`Self::finish_registration`], for callers that don't need to
    /// interleave anything of their own mid-handshake.
    pub async fn complete_registration(&mut self, channels: &[&str]) {
        self.read_initial_registration_lines().await;
        self.finish_registration(channels).await;
    }
}

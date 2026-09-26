//! `reference/channel-local` (T11): a minimal `credential_mode: local`
//! adapter. Not scaffolding -- this IS the deliverable the user asked to
//! have built and tested: obtains its capability token exactly as a real
//! adapter would (a mounted file, architecture §6.2 -- no different for a
//! tunnel token than for a broker token), sends a real HTTP CONNECT to the
//! real broker, and proves a byte-opaque round trip through it. Reused,
//! via KUBECLAW_TUNNEL_TARGET/KUBECLAW_TOKEN_PATH overrides, as the e2e's
//! generic tunnel-probe binary for the tool-Job-denied and
//! destination-denied negative tests (Task 10/11) -- one binary, driven by
//! env vars, rather than four bespoke ones.
//!
//! Runs the broker leg over plain TCP, not TLS: `kubeclaw-broker`'s 8443
//! listener (`crates/broker/src/bin/kubeclaw-broker.rs`) is a bare
//! `tokio::net::TcpListener` -- the broker never terminates TLS itself
//! (spec T9: "the broker sees an opaque TLS session it cannot inspect");
//! a real Signal/iMessage adapter would open its OWN TLS session to its
//! provider only after this CONNECT upgrade completes, entirely outside
//! anything the broker (or this probe) touches.
//!
//! ## Env contract
//! - `KUBECLAW_BROKER_CONNECT_ADDR` -- `host:port` of the broker's 8443
//!   listener.
//! - `KUBECLAW_TUNNEL_TARGET` -- the CONNECT authority, which must exactly
//!   match a catalog `Tunnel` entry's `tunnel_host:tunnel_port` (T14).
//! - `KUBECLAW_TOKEN_PATH` -- default `/var/run/kubeclaw/token`, same
//!   fixed-path convention every other reference workload uses (architecture
//!   §6.2). Overridable, not hardcoded like `reference/tool-http-get`'s
//!   `TOKEN_PATH` const, because this binary is reused for several distinct
//!   e2e Jobs (Task 10/11), each mounting its own token at its own path.
//! - `KUBECLAW_PROBE_PAYLOAD` -- default `kubeclaw-tunnel-probe`; bytes
//!   written after a successful upgrade, echoed back and compared.
//!
//! ## Output contract (exact strings, machine-parseable, matched on by
//! Task 10/11's e2e assertions -- do not change without updating them)
//! - `TUNNEL_OK: <echoed text>`, exit 0 -- the CONNECT upgraded (status
//!   200) and the echoed payload matched exactly what was sent.
//! - `TUNNEL_DENIED status=<code>`, exit 1 -- the broker's CONNECT response
//!   carried an explicit refusal status: any `4xx` (in practice 400/401/
//!   403/404 out of `crates/broker/src/connect.rs`'s `handle`). This is the
//!   ONLY case that prints `TUNNEL_DENIED`, and the code always follows a
//!   literal `status=`, e.g. `TUNNEL_DENIED status=403` -- a downstream
//!   assertion can match on the fixed prefix `TUNNEL_DENIED status=403`.
//! - `TUNNEL_ERROR: <detail>`, exit 1 -- anything else: a `5xx` (502
//!   upstream-connect-failed, 503 concurrency-capped -- both operational
//!   conditions, not a policy refusal), a malformed/unparseable response, a
//!   mismatched echo, or a transport failure (DNS, connection refused,
//!   reset, timeout, missing token file). The distinction matters because
//!   Task 10's negative e2e proof asserts specifically on `TUNNEL_DENIED`
//!   (the broker actively refused) and must NOT pass vacuously if the Job
//!   merely failed for an unrelated reason -- `TUNNEL_ERROR` is always
//!   treated as a FAILURE, never as a denial.
//!
//! The bearer token itself is never logged or printed anywhere in this
//! binary, including in `TUNNEL_ERROR` detail strings.

use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// The outcome vocabulary Task 10/11's e2e assertions key on -- see this
/// module's own doc comment for the exact printed strings and why a
/// three-way outcome (not a bare success/failure) matters.
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Ok(String),
    /// Carries the numeric status the broker refused the CONNECT with.
    Denied(u16),
    Error(String),
}

fn read_token(path: &str) -> anyhow::Result<String> {
    std::fs::read_to_string(path)
        .map(|s| s.trim().to_string())
        .map_err(|e| anyhow::anyhow!("reading capability token at {path}: {e}"))
}

/// The broker's capability-token header (must match
/// `crates/broker/src/connect.rs`'s use of `kubeclaw_proto::TOKEN_HEADER`
/// exactly). Deliberately a local literal, not an import of
/// `kubeclaw_proto::TOKEN_HEADER`, for the same reason
/// `reference/tool-http-get` keeps its own copy: this crate stands in for
/// a third-party adapter author, who can only get this value from
/// published documentation, not our internal crates.
const TOKEN_HEADER: &str = "x-kubeclaw-token";

/// Builds the raw CONNECT request line + headers this binary sends --
/// split out so it is unit-testable without a real socket.
fn connect_request(authority: &str, token: &str) -> String {
    format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n{TOKEN_HEADER}: {token}\r\n\r\n")
}

/// Parses the status line out of a raw HTTP response's leading bytes --
/// this binary never needs the rest of the response (a successful CONNECT
/// carries no body; the upgrade begins immediately after the blank line).
fn parse_status_line(resp: &str) -> Option<u16> {
    let first_line = resp.lines().next()?;
    let code = first_line.split_whitespace().nth(1)?;
    code.parse().ok()
}

/// Classifies a non-200 CONNECT status as an explicit refusal (`4xx`,
/// `Denied`) or an operational failure (everything else -- `5xx`, or any
/// other range) that the e2e must not treat as a denial. See this module's
/// doc comment for the full rationale.
fn classify_non_200(code: u16) -> Outcome {
    if (400..500).contains(&code) {
        Outcome::Denied(code)
    } else {
        Outcome::Error(format!("unexpected CONNECT status {code}"))
    }
}

async fn run_probe(broker_addr: &str, tunnel_target: &str, token: &str, payload: &str) -> Outcome {
    let mut sock = match TcpStream::connect(broker_addr).await {
        Ok(s) => s,
        Err(e) => return Outcome::Error(format!("connecting to broker at {broker_addr}: {e}")),
    };
    let req = connect_request(tunnel_target, token);
    if let Err(e) = sock.write_all(req.as_bytes()).await {
        return Outcome::Error(format!("sending CONNECT request: {e}"));
    }
    let mut buf = vec![0u8; 4096];
    let n = match tokio::time::timeout(Duration::from_secs(10), sock.read(&mut buf)).await {
        Ok(Ok(n)) if n > 0 => n,
        Ok(Ok(_)) => {
            return Outcome::Error("broker closed the connection with no response".to_string())
        }
        Ok(Err(e)) => return Outcome::Error(format!("reading CONNECT response: {e}")),
        Err(_) => return Outcome::Error("timed out waiting for a CONNECT response".to_string()),
    };
    let resp = String::from_utf8_lossy(&buf[..n]).to_string();
    match parse_status_line(&resp) {
        Some(200) => {}
        Some(code) => return classify_non_200(code),
        None => return Outcome::Error(format!("unparseable CONNECT response: {resp:?}")),
    }

    if let Err(e) = sock.write_all(payload.as_bytes()).await {
        return Outcome::Error(format!("writing probe payload after upgrade: {e}"));
    }
    let mut echoed = vec![0u8; payload.len()];
    match tokio::time::timeout(Duration::from_secs(10), sock.read_exact(&mut echoed)).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => return Outcome::Error(format!("reading echoed payload: {e}")),
        Err(_) => return Outcome::Error("timed out waiting for the echoed payload".to_string()),
    }
    let echoed = String::from_utf8_lossy(&echoed).to_string();
    if echoed == payload {
        Outcome::Ok(echoed)
    } else {
        Outcome::Error(format!(
            "echoed payload did not match: got {echoed:?}, want {payload:?}"
        ))
    }
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt::init();
    let broker_addr = std::env::var("KUBECLAW_BROKER_CONNECT_ADDR")
        .expect("KUBECLAW_BROKER_CONNECT_ADDR must be set");
    let tunnel_target =
        std::env::var("KUBECLAW_TUNNEL_TARGET").expect("KUBECLAW_TUNNEL_TARGET must be set");
    let token_path = std::env::var("KUBECLAW_TOKEN_PATH")
        .unwrap_or_else(|_| "/var/run/kubeclaw/token".to_string());
    let payload = std::env::var("KUBECLAW_PROBE_PAYLOAD")
        .unwrap_or_else(|_| "kubeclaw-tunnel-probe".to_string());

    let token = match read_token(&token_path) {
        Ok(t) => t,
        Err(e) => {
            println!("TUNNEL_ERROR: {e}");
            std::process::exit(1);
        }
    };

    match run_probe(&broker_addr, &tunnel_target, &token, &payload).await {
        Outcome::Ok(echoed) => {
            println!("TUNNEL_OK: {echoed}");
            std::process::exit(0);
        }
        Outcome::Denied(code) => {
            println!("TUNNEL_DENIED status={code}");
            std::process::exit(1);
        }
        Outcome::Error(detail) => {
            println!("TUNNEL_ERROR: {detail}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connect_request_carries_the_authority_and_token() {
        let req = connect_request("tcp-echo:9000", "abc.def.ghi");
        assert!(req.starts_with("CONNECT tcp-echo:9000 HTTP/1.1\r\n"));
        assert!(req.contains("x-kubeclaw-token: abc.def.ghi\r\n"));
        assert!(req.ends_with("\r\n\r\n"));
    }

    #[test]
    fn parse_status_line_extracts_the_numeric_code() {
        assert_eq!(parse_status_line("HTTP/1.1 200 OK\r\n\r\n"), Some(200));
        assert_eq!(
            parse_status_line("HTTP/1.1 403 Forbidden\r\n\r\n"),
            Some(403)
        );
    }

    #[test]
    fn parse_status_line_returns_none_for_garbage() {
        assert_eq!(parse_status_line("not a response"), None);
    }

    #[test]
    fn classify_non_200_treats_4xx_as_denied() {
        assert_eq!(classify_non_200(400), Outcome::Denied(400));
        assert_eq!(classify_non_200(401), Outcome::Denied(401));
        assert_eq!(classify_non_200(403), Outcome::Denied(403));
        assert_eq!(classify_non_200(404), Outcome::Denied(404));
        assert_eq!(classify_non_200(499), Outcome::Denied(499));
    }

    /// The controller ruling this crate implements: an operational failure
    /// (the broker's own 5xx statuses -- 502 upstream-connect-failed, 503
    /// concurrency-capped) is NOT a policy refusal and must classify as
    /// `Error`, never `Denied`, even though it is still a non-200 status.
    #[test]
    fn classify_non_200_treats_5xx_as_error_not_denied() {
        assert_eq!(
            classify_non_200(502),
            Outcome::Error("unexpected CONNECT status 502".to_string())
        );
        assert_eq!(
            classify_non_200(503),
            Outcome::Error("unexpected CONNECT status 503".to_string())
        );
    }

    #[tokio::test]
    async fn run_probe_reports_ok_on_a_real_echo_round_trip() {
        // A real broker is not needed to unit-test this function's OWN
        // logic: a bare TCP listener that plays the broker's part (a
        // literal "HTTP/1.1 200 OK\r\n\r\n" then an echo) is enough to
        // prove run_probe's request/response/echo handling end to end.
        // Task 10/11's e2e tests are what prove the REAL broker's part.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let n = sock.read(&mut buf).await.unwrap();
            assert!(String::from_utf8_lossy(&buf[..n]).starts_with("CONNECT "));
            sock.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
            let n = sock.read(&mut buf).await.unwrap();
            sock.write_all(&buf[..n]).await.unwrap();
        });
        let outcome = run_probe(&addr.to_string(), "tcp-echo:9000", "tok", "hello").await;
        assert_eq!(outcome, Outcome::Ok("hello".to_string()));
    }

    #[tokio::test]
    async fn run_probe_reports_denied_on_a_403_refusal() {
        // Positive control is the test above (the same function, a 200
        // instead of a 403, succeeds).
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf).await.unwrap();
            sock.write_all(b"HTTP/1.1 403 Forbidden\r\n\r\n")
                .await
                .unwrap();
        });
        let outcome = run_probe(&addr.to_string(), "tcp-echo:9000", "tok", "hello").await;
        assert_eq!(outcome, Outcome::Denied(403));
    }

    /// Controller ruling regression test: a 5xx (operational failure, not
    /// a policy refusal) must classify as `Error`, never `Denied` -- the
    /// distinction Task 10's e2e relies on to avoid a vacuously-passing
    /// negative assertion.
    #[tokio::test]
    async fn run_probe_reports_error_on_a_5xx_status() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf).await.unwrap();
            sock.write_all(b"HTTP/1.1 503 Service Unavailable\r\n\r\n")
                .await
                .unwrap();
        });
        let outcome = run_probe(&addr.to_string(), "tcp-echo:9000", "tok", "hello").await;
        assert_eq!(
            outcome,
            Outcome::Error("unexpected CONNECT status 503".to_string())
        );
    }

    #[tokio::test]
    async fn run_probe_reports_error_on_connection_refused() {
        // Bind then immediately drop, so nothing is listening on this port.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let outcome = run_probe(&addr.to_string(), "tcp-echo:9000", "tok", "hello").await;
        match outcome {
            Outcome::Error(detail) => assert!(detail.contains("connecting to broker")),
            other => panic!("expected Error, got {other:?}"),
        }
    }
}

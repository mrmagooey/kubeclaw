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
/// an independent adapter author, who can only get this value from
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

/// The default real-world timeout for every network step below: dialing
/// the broker, reading its CONNECT response headers, and reading the
/// echoed payload. Fix round 1, item 1: `run_probe` used to dial the
/// broker with no timeout at all -- a black-holed `broker_addr` (dropped
/// packets, no RST) hung the probe forever instead of ever reaching
/// `TUNNEL_ERROR`. Every step now shares this same bound via `with_timeout`
/// below, `run_probe`'s only public entry point fixes it at this constant,
/// and tests inject a much shorter one through `run_probe_with_timeout` so
/// they don't have to wait out a real 10s to prove the mapping.
const DEFAULT_STEP_TIMEOUT: Duration = Duration::from_secs(10);

/// A CONNECT response's header block (status line + any other headers)
/// must arrive within this many bytes of a `\r\n\r\n` terminator or the
/// probe gives up -- fix round 1, item 2: bounds how much of a
/// pathological or malicious response `read_connect_response` will ever
/// buffer while hunting for the terminator.
const MAX_HEADER_BYTES: usize = 8192;

/// Races `fut` against `timeout`, collapsing both an inner I/O error and
/// an elapsed deadline into a single `Outcome::Error` -- the one seam this
/// binary's every network step (connect, each header read, the payload
/// echo read) shares, so the "what were we doing" text and the timeout
/// bound live in exactly one place.
async fn with_timeout<T>(
    fut: impl std::future::Future<Output = std::io::Result<T>>,
    timeout: Duration,
    what: &str,
) -> Result<T, Outcome> {
    match tokio::time::timeout(timeout, fut).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(Outcome::Error(format!("{what}: {e}"))),
        Err(_) => Err(Outcome::Error(format!("timed out {what}"))),
    }
}

/// Reads the raw response byte-by-chunk until a `\r\n\r\n` header
/// terminator is found (fix round 1, item 2: the previous version read
/// ONE `sock.read` call and assumed the whole header block -- including
/// the terminator -- landed in it, which a response split across TCP
/// segments, or a slow/chunked writer, can violate). Returns the parsed
/// status code plus whatever bytes arrived *after* the terminator in the
/// same read(s): those are already the start of the tunnel payload and
/// must be handed back rather than discarded, since a fast peer may pack
/// the upgrade response and the first payload bytes into the same segment.
async fn read_connect_response(
    sock: &mut TcpStream,
    timeout: Duration,
) -> Result<(u16, Vec<u8>), Outcome> {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = match with_timeout(sock.read(&mut chunk), timeout, "reading CONNECT response").await
        {
            Ok(0) => {
                return Err(Outcome::Error(
                    "broker closed the connection with no response".to_string(),
                ))
            }
            Ok(n) => n,
            Err(outcome) => return Err(outcome),
        };
        buf.extend_from_slice(&chunk[..n]);
        if buf.len() > MAX_HEADER_BYTES {
            return Err(Outcome::Error(format!(
                "CONNECT response header exceeded {MAX_HEADER_BYTES} bytes without a blank line"
            )));
        }
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let header_text = String::from_utf8_lossy(&buf[..pos]).to_string();
            let leftover = buf[pos + 4..].to_vec();
            return match parse_status_line(&header_text) {
                Some(status) => Ok((status, leftover)),
                None => Err(Outcome::Error(format!(
                    "unparseable CONNECT response: {header_text:?}"
                ))),
            };
        }
    }
}

/// The same probe `run_probe` runs, but with an injectable per-step
/// timeout -- exists so tests can prove the timeout-handling paths without
/// waiting out `DEFAULT_STEP_TIMEOUT`'s real 10 seconds.
async fn run_probe_with_timeout(
    broker_addr: &str,
    tunnel_target: &str,
    token: &str,
    payload: &str,
    timeout: Duration,
) -> Outcome {
    let mut sock = match with_timeout(
        TcpStream::connect(broker_addr),
        timeout,
        &format!("connecting to broker at {broker_addr}"),
    )
    .await
    {
        Ok(s) => s,
        Err(outcome) => return outcome,
    };
    let req = connect_request(tunnel_target, token);
    if let Err(e) = sock.write_all(req.as_bytes()).await {
        return Outcome::Error(format!("sending CONNECT request: {e}"));
    }

    let (status, leftover) = match read_connect_response(&mut sock, timeout).await {
        Ok(pair) => pair,
        Err(outcome) => return outcome,
    };
    match status {
        200 => {}
        code => return classify_non_200(code),
    }

    if let Err(e) = sock.write_all(payload.as_bytes()).await {
        return Outcome::Error(format!("writing probe payload after upgrade: {e}"));
    }
    // Bytes already captured after the header terminator (`leftover`) are
    // the start of the echoed payload -- start from those instead of
    // discarding them, then keep reading only as much more as is needed.
    let mut echoed = leftover;
    while echoed.len() < payload.len() {
        let mut chunk = vec![0u8; payload.len() - echoed.len()];
        match with_timeout(sock.read(&mut chunk), timeout, "reading the echoed payload").await {
            Ok(0) => {
                return Outcome::Error(
                    "broker closed the connection before the echoed payload arrived".to_string(),
                )
            }
            Ok(n) => echoed.extend_from_slice(&chunk[..n]),
            Err(outcome) => return outcome,
        }
    }
    echoed.truncate(payload.len());
    let echoed = String::from_utf8_lossy(&echoed).to_string();
    if echoed == payload {
        Outcome::Ok(echoed)
    } else {
        Outcome::Error(format!(
            "echoed payload did not match: got {echoed:?}, want {payload:?}"
        ))
    }
}

async fn run_probe(broker_addr: &str, tunnel_target: &str, token: &str, payload: &str) -> Outcome {
    run_probe_with_timeout(
        broker_addr,
        tunnel_target,
        token,
        payload,
        DEFAULT_STEP_TIMEOUT,
    )
    .await
}

#[tokio::main]
async fn main() {
    // PID 1 gets no default SIGTERM action: exit promptly (0) instead of
    // making the kubelet wait out the grace period. Test vehicle, so no drain.
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate()).expect("install SIGTERM handler");
        let mut int = signal(SignalKind::interrupt()).expect("install SIGINT handler");
        tokio::spawn(async move {
            tokio::select! { _ = term.recv() => {}, _ = int.recv() => {} }
            std::process::exit(0);
        });
    }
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

    /// Fix round 1, item 1: `TcpStream::connect` must be bounded by a
    /// timeout, not left to hang forever against a broker address that
    /// never answers. `198.51.100.1` is RFC 5737 TEST-NET-2 -- reserved
    /// for documentation/examples and never assigned to a real host --
    /// and empirically, on this host, a connect to it is routed out the
    /// default gateway and silently dropped rather than immediately
    /// rejected (unlike RFC 1918 private addresses off this host's own
    /// subnets, which come back instantly as "No route to host" and would
    /// hit the connection-refused path above, not the timeout path). Port
    /// 9 (discard) keeps this test from accidentally depending on which
    /// service, if any, happens to run there. A short injected timeout
    /// (well under the OS's own multi-second connect timeout for a
    /// silently-dropped SYN) keeps this test fast and deterministic rather
    /// than waiting out the real 10s default.
    #[tokio::test]
    #[ignore = "environment-dependent smoke test: run manually where TEST-NET-2 (198.51.100.0/24) is black-holed"]
    async fn run_probe_reports_error_when_the_broker_address_never_answers() {
        let outcome = run_probe_with_timeout(
            "198.51.100.1:9",
            "tcp-echo:9000",
            "tok",
            "hello",
            Duration::from_millis(200),
        )
        .await;
        match outcome {
            Outcome::Error(detail) => assert!(
                detail.contains("timed out") && detail.contains("connecting to broker"),
                "unexpected detail: {detail}"
            ),
            other => panic!("expected Error, got {other:?}"),
        }
    }

    /// Fix round 1, item 1 (unit-level companion to the network test
    /// above): proves `with_timeout`'s own mapping in isolation, with zero
    /// network dependency at all -- a future that never resolves
    /// (`std::future::pending`) against a short timeout must map to
    /// `Outcome::Error` mentioning both "timed out" and the caller-supplied
    /// `what` description.
    #[tokio::test]
    async fn with_timeout_maps_a_never_resolving_future_to_a_timeout_error() {
        let fut = std::future::pending::<std::io::Result<()>>();
        let result = with_timeout(fut, Duration::from_millis(10), "waiting for nothing").await;
        match result {
            Err(Outcome::Error(detail)) => {
                assert!(detail.contains("timed out"));
                assert!(detail.contains("waiting for nothing"));
            }
            other => panic!("expected a timeout Error, got {other:?}"),
        }
    }

    /// Fix round 1, item 2: the CONNECT status line may arrive split
    /// across more than one TCP segment/write -- `read_connect_response`
    /// must accumulate across reads and only parse once the `\r\n\r\n`
    /// terminator has actually been seen, not assume a single `read` call
    /// carries the whole header block.
    #[tokio::test]
    async fn run_probe_reports_ok_when_the_status_line_arrives_in_two_writes() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let n = sock.read(&mut buf).await.unwrap();
            assert!(String::from_utf8_lossy(&buf[..n]).starts_with("CONNECT "));
            sock.write_all(b"HTTP/1.1 20").await.unwrap();
            sock.flush().await.unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
            sock.write_all(b"0 OK\r\n\r\n").await.unwrap();
            let n = sock.read(&mut buf).await.unwrap();
            sock.write_all(&buf[..n]).await.unwrap();
        });
        let outcome = run_probe(&addr.to_string(), "tcp-echo:9000", "tok", "hello").await;
        assert_eq!(outcome, Outcome::Ok("hello".to_string()));
    }

    /// Fix round 1, item 2: leftover bytes read past the `\r\n\r\n`
    /// terminator in the SAME read as the header block (a fast peer that
    /// packs the upgrade response and the first payload bytes into one
    /// segment) must be kept as the start of the tunnel payload, not
    /// dropped.
    #[tokio::test]
    async fn run_probe_reports_ok_when_header_and_payload_arrive_in_one_write() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf).await.unwrap();
            // The header terminator AND the full echoed payload in one
            // single write -- `read_connect_response`'s first `read` call
            // will see all of it at once.
            sock.write_all(b"HTTP/1.1 200 OK\r\n\r\nhello")
                .await
                .unwrap();
        });
        let outcome = run_probe(&addr.to_string(), "tcp-echo:9000", "tok", "hello").await;
        assert_eq!(outcome, Outcome::Ok("hello".to_string()));
    }

    /// Fix round 1, item 2: a response that never produces a `\r\n\r\n`
    /// terminator within `MAX_HEADER_BYTES` must give up with an `Error`,
    /// not buffer an unbounded amount of attacker- or bug-controlled data.
    #[tokio::test]
    async fn run_probe_reports_error_when_the_header_block_exceeds_the_bound() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf).await.unwrap();
            // Over MAX_HEADER_BYTES of junk, no blank line anywhere in it.
            let junk = vec![b'x'; MAX_HEADER_BYTES + 1];
            let _ = sock.write_all(&junk).await;
        });
        let outcome = run_probe(&addr.to_string(), "tcp-echo:9000", "tok", "hello").await;
        match outcome {
            Outcome::Error(detail) => assert!(detail.contains("exceeded")),
            other => panic!("expected Error, got {other:?}"),
        }
    }
}

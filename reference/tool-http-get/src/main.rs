use anyhow::Context;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;
use std::io::Read;
use std::time::Duration;

#[derive(Deserialize)]
struct ToolInvocation {
    #[allow(dead_code)]
    tool: String,
    arguments: Value,
    #[allow(dead_code)]
    turn_id: String,
    #[allow(dead_code)]
    workspace: String,
}

#[derive(Serialize, Debug, PartialEq)]
struct ContentBlock {
    #[serde(rename = "type")]
    kind: String,
    text: String,
}

#[derive(Serialize, Debug, PartialEq)]
struct CallToolResult {
    content: Vec<ContentBlock>,
    #[serde(rename = "isError")]
    is_error: bool,
}

const TOKEN_PATH: &str = "/var/run/kubeclaw/token";
const BASE_URL_ENV: &str = "HTTP_GET_BASE_URL";

/// The token is a FILE, not an env var (spec §6.2) — env leaks to `ps`,
/// crash dumps and child processes. A missing file must fail loudly and
/// specifically, not panic and not silently proceed unauthenticated.
fn read_token(path: &str) -> anyhow::Result<String> {
    fs::read_to_string(path)
        .map(|s| s.trim().to_string())
        .with_context(|| format!("reading capability token at {path}"))
}

/// The broker's capability-token header (must match
/// `crates/broker/src/proxy.rs`'s `TOKEN_HEADER` exactly). Deliberately not
/// `Authorization`: the broker strips `Authorization` unconditionally on
/// every request, before it even decides whether a route is credentialled,
/// so a workload's own `Authorization` header can never survive alongside —
/// or instead of — the real secret the broker stamps there itself. Sending
/// the capability token as `Authorization: Bearer` (as this tool did before
/// this was caught by e2e testing) makes the broker see no token at all and
/// reject every request with 401, valid or expired alike.
///
/// Deliberately a local literal, not an import of `kubeclaw_proto::TOKEN_HEADER`,
/// even though this workspace could reach across and import it: this crate
/// stands in for a *third-party* tool author, who can never depend on our
/// internal crates and can only get this value from published documentation.
/// If this were an import, this reference implementation would stop
/// demonstrating what an outside author actually has to do. The guard
/// against the two copies drifting isn't a shared type here — it's e2e
/// assertion 2 (the credentialled route stamping the real secret), which
/// runs this real tool against the real broker in a cluster and fails if
/// the header names ever disagree.
const TOKEN_HEADER: &str = "x-kubeclaw-token";

/// Upstream failures (4xx/5xx, connection errors) are reported as a normal
/// `CallToolResult` with `isError: true`, not as a process failure — the
/// GET happened, it just didn't succeed, and the model should see why.
/// Only invocation-level problems (bad JSON in, missing token) are process
/// failures (non-zero exit).
/// Where a call goes. `Base` is the original path-addressed broker route (needs `HTTP_GET_BASE_URL`); `Url` is an
/// absolute http(s) URL with no capability header (vehicle-only; reqwest applies `HTTPS_PROXY` to https only, so an http URL is
/// always direct).
#[derive(Debug, PartialEq, Eq)]
enum Target {
    Base { base: String, path: String },
    Url(String),
}

fn target(arguments: &Value, base_url: Option<String>) -> anyhow::Result<Target> {
    if let Some(url) = arguments.get("url").and_then(Value::as_str) {
        anyhow::ensure!(
            url.starts_with("https://") || url.starts_with("http://"),
            "url must be an http or https URL"
        );
        return Ok(Target::Url(url.to_string()));
    }
    let base = base_url.with_context(|| {
        format!("{BASE_URL_ENV} not set — expected from the credential catalog")
    })?;
    let path = arguments
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or("/")
        .to_string();
    Ok(Target::Base { base, path })
}

/// The tool's HTTP client. reqwest reads `HTTPS_PROXY` / `https_proxy` itself (system proxy support is on by default);
/// `ca_pem` adds one root certificate on top of the built-in trust store (the e2e fixture's private CA).
fn build_client(ca_pem: Option<&str>) -> anyhow::Result<reqwest::Client> {
    let mut b = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        // A dropped SYN (a NetworkPolicy deny) must surface as a connect error before the 30 s Job deadline.
        .connect_timeout(Duration::from_secs(10))
        // Spec E14: a 3xx must reach this tool, not be followed inside `.send()`.
        .redirect(reqwest::redirect::Policy::none());
    if let Some(pem) = ca_pem {
        b = b.add_root_certificate(
            reqwest::Certificate::from_pem(pem.as_bytes()).context("parsing ca_pem")?,
        );
    }
    b.build().context("building HTTP client")
}

async fn do_get(
    base_url: &str,
    path: &str,
    token: &str,
    client: &reqwest::Client,
) -> CallToolResult {
    fetch(&format!("{base_url}{path}"), Some(token), client).await
}

/// reqwest's `Display` omits the cause (a TLS verification failure is only in `source()`); the model should see it.
fn error_chain(e: &dyn std::error::Error) -> String {
    let mut out = e.to_string();
    let mut cur = e.source();
    while let Some(c) = cur {
        out.push_str(": ");
        out.push_str(&c.to_string());
        cur = c.source();
    }
    out
}

async fn fetch(url: &str, token: Option<&str>, client: &reqwest::Client) -> CallToolResult {
    let mut req = client.get(url);
    if let Some(t) = token {
        req = req.header(TOKEN_HEADER, t);
    }
    match req.send().await {
        Ok(resp) => {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            if status.is_success() {
                CallToolResult {
                    content: vec![ContentBlock {
                        kind: "text".into(),
                        text: body,
                    }],
                    is_error: false,
                }
            } else {
                CallToolResult {
                    content: vec![ContentBlock {
                        kind: "text".into(),
                        text: format!("upstream returned {status}: {body}"),
                    }],
                    is_error: true,
                }
            }
        }
        Err(e) => CallToolResult {
            content: vec![ContentBlock {
                kind: "text".into(),
                text: format!("request failed: {}", error_chain(&e)),
            }],
            is_error: true,
        },
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // A single, one-shot, blocking read before any async work starts is
    // fine on a tokio worker thread for a CLI this small; there is nothing
    // else running concurrently to starve.
    let mut input = String::new();
    std::io::stdin()
        .read_to_string(&mut input)
        .context("reading invocation from stdin")?;
    let invocation: ToolInvocation =
        serde_json::from_str(&input).context("parsing invocation JSON")?;

    let token = read_token(TOKEN_PATH)?;
    let ca_pem = invocation.arguments.get("ca_pem").and_then(Value::as_str);
    let client = build_client(ca_pem)?;
    let result = match target(&invocation.arguments, std::env::var(BASE_URL_ENV).ok())? {
        Target::Url(url) => fetch(&url, None, &client).await,
        Target::Base { base, path } => do_get(&base, &path, &token, &client).await,
    };

    println!("{}", serde_json::to_string(&result)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// Contract-seam regression test: the broker (`crates/broker/src/proxy.rs`)
    /// reads the capability token from `x-kubeclaw-token` and unconditionally
    /// strips `Authorization` before ever looking at it. This tool used to
    /// send the token via `.bearer_auth()` (i.e. `Authorization: Bearer`),
    /// which the broker would silently discard, 401-ing every request
    /// regardless of token validity — nothing in M1 caught this because
    /// Task 12's conformance harness only ever ran this tool against a mock
    /// upstream, never a real broker. Pin the wire contract here so a future
    /// change can't reintroduce the mismatch without a fast, cluster-free
    /// test catching it.
    ///
    /// This test pins the published wire value by comparing against an
    /// independently-written literal `"x-kubeclaw-token"`, rather than
    /// re-reading the local `TOKEN_HEADER` constant. This catches drift in
    /// this tool's constant — if the constant is edited independently of
    /// the broker's copy, the test fails. It also verifies the token is
    /// sent via the header and not via `Authorization`. Note: this catches
    /// drift in this tool's direction only; the broker's copy drifting is
    /// caught by e2e runs against a real broker.
    ///
    /// Inspects the mock server's recorded request directly, rather than a
    /// second mock matching on header presence: a mock that requires a
    /// header to be *absent* can't be expressed as "does this mock match",
    /// since a non-matching mock proves nothing about what was actually
    /// sent — it could as easily mean the request just didn't fire.
    #[tokio::test]
    async fn token_is_sent_via_the_broker_header_not_authorization() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/status"))
            .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
            .mount(&server)
            .await;

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let result = do_get(&server.uri(), "/status", "the-token", &client).await;
        assert!(!result.is_error, "request failed: {result:?}");

        let requests = server
            .received_requests()
            .await
            .expect("request recording enabled");
        assert_eq!(requests.len(), 1, "expected exactly one upstream request");
        let sent = &requests[0];
        assert_eq!(
            sent.headers
                .get("x-kubeclaw-token")
                .map(|v| v.to_str().unwrap()),
            Some("the-token"),
            "capability token must be sent via the x-kubeclaw-token header"
        );
        assert!(
            sent.headers.get("authorization").is_none(),
            "the capability token must never be sent via Authorization - \
             the broker strips that header unconditionally before it ever \
             checks for a token, so a request shaped this way always 401s \
             regardless of the token's validity"
        );
    }

    #[tokio::test]
    async fn successful_get_returns_non_error_result_with_body() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/status"))
            .respond_with(ResponseTemplate::new(200).set_body_string("all good"))
            .mount(&server)
            .await;

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let result = do_get(&server.uri(), "/status", "tok", &client).await;

        assert_eq!(
            result,
            CallToolResult {
                content: vec![ContentBlock {
                    kind: "text".into(),
                    text: "all good".into()
                }],
                is_error: false,
            }
        );
    }

    #[tokio::test]
    async fn upstream_error_status_is_reported_as_is_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/status"))
            .respond_with(ResponseTemplate::new(503).set_body_string("down"))
            .mount(&server)
            .await;

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let result = do_get(&server.uri(), "/status", "tok", &client).await;

        assert!(result.is_error);
        assert!(result.content[0].text.contains("503"));
    }

    #[test]
    fn missing_token_file_is_a_readable_error_not_a_panic() {
        let err = read_token("/no/such/path/token").unwrap_err();
        assert!(err.to_string().contains("/no/such/path/token"));
    }

    /// Spec E14: a 3xx from the broker must surface to this tool, not be
    /// silently followed inside `.send()` — the whole point of the broker
    /// returning a redirect unfollowed (rather than dialing it itself) is
    /// defeated one hop later if this tool's own client just follows it.
    #[tokio::test]
    async fn a_redirect_from_the_broker_is_surfaced_not_followed() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/status"))
            .respond_with(
                ResponseTemplate::new(302).insert_header("Location", "http://127.0.0.1:1/internal"),
            )
            .mount(&server)
            .await;

        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let result = do_get(&server.uri(), "/status", "tok", &client).await;

        // A 3xx has no is_success() and no body worth reporting as a
        // successful GET -- do_get's existing branching (status.is_success())
        // already reports it as isError:true; what this test pins is that
        // the request landed exactly once (no second hop was attempted).
        assert!(result.is_error);
        assert!(result.content[0].text.contains("302"));

        let requests = server.received_requests().await.unwrap();
        assert_eq!(
            requests.len(),
            1,
            "the redirect must not have been followed to a second request"
        );
    }

    /// The new `url` mode sends NO capability header (the proxy credential is the only one).
    #[tokio::test]
    async fn a_direct_url_fetch_sends_no_capability_header() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/get"))
            .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
            .mount(&server)
            .await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let r = fetch(&format!("{}/get", server.uri()), None, &client).await;
        assert!(!r.is_error, "{r:?}");
        let sent = &server.received_requests().await.unwrap()[0];
        assert!(sent.headers.get("x-kubeclaw-token").is_none());
        assert!(sent.headers.get("authorization").is_none());
    }

    #[test]
    fn target_prefers_url_and_accepts_only_http_and_https() {
        let args = serde_json::json!({"url": "https://x.pub.acme.test:8443/get"});
        assert_eq!(
            target(&args, None).unwrap(),
            Target::Url("https://x.pub.acme.test:8443/get".into())
        );
        assert!(matches!(
            target(&serde_json::json!({"path": "/p"}), Some("http://b".into())).unwrap(),
            Target::Base { .. }
        ));
        assert!(target(&serde_json::json!({"path": "/p"}), None).is_err());
        assert_eq!(
            target(&serde_json::json!({"url": "http://192.168.58.10:18080/get"}), None).unwrap(),
            Target::Url("http://192.168.58.10:18080/get".into()),
            "plain http is allowed (a direct-egress fixture); reqwest sends it past HTTPS_PROXY"
        );
        for bad in ["ftp://x.test/", "file:///etc/passwd", "HTTP://x.test/", "x.test/get", "//x.test/", ""] {
            assert!(target(&serde_json::json!({"url": bad}), None).is_err(), "{bad:?}");
        }
    }

    /// A connect to an unreachable address fails fast (well under the 30 s overall timeout) with a connect or timeout
    /// error. It does not prove the 10 s connect timeout itself: a host with no route fails at once.
    #[tokio::test]
    async fn a_connect_to_an_unreachable_address_fails_fast() {
        let client = build_client(None).unwrap();
        let start = std::time::Instant::now();
        let err = client.get("http://10.255.255.1:81/").send().await.unwrap_err();
        let text = error_chain(&err);
        eprintln!("connect failure text: {text}");
        assert!(start.elapsed() < Duration::from_secs(15), "took {:?}: {text}", start.elapsed());
        assert!(err.is_connect() || err.is_timeout(), "{text}");
    }

    #[test]
    fn build_client_accepts_no_ca_and_refuses_garbage() {
        assert!(build_client(None).is_ok());
        // reqwest's rustls backend accepts a PEM with no certificates; a malformed certificate body is the real
        // refusal.
        assert!(build_client(Some(
            "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n"
        ))
        .is_err());
    }

    /// A stock reqwest client honours HTTPS_PROXY and preempts Basic auth from its userinfo.
    /// base64("kubeclaw:tok-123") = a3ViZWNsYXc6dG9rLTEyMw==
    #[tokio::test]
    async fn the_client_honors_https_proxy_env_and_sends_basic_userinfo() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = s.read(&mut buf).await.unwrap();
            let _ = s
                .write_all(b"HTTP/1.1 403 Forbidden\r\ncontent-length: 0\r\n\r\n")
                .await;
            String::from_utf8_lossy(&buf[..n]).to_string()
        });
        // The only test reading the process env: every other test's client is `.no_proxy()`. Restore any prior value.
        let prior = std::env::var_os("HTTPS_PROXY");
        std::env::set_var("HTTPS_PROXY", format!("http://kubeclaw:tok-123@{addr}"));
        let client = build_client(None).unwrap();
        match prior {
            Some(v) => std::env::set_var("HTTPS_PROXY", v),
            None => std::env::remove_var("HTTPS_PROXY"),
        }
        let r = fetch("https://api.example.test:8443/get", None, &client).await;
        assert!(r.is_error, "the proxy refused the CONNECT: {r:?}");
        let head = seen.await.unwrap();
        assert!(
            head.starts_with("CONNECT api.example.test:8443 HTTP/1.1"),
            "{head}"
        );
        assert!(head.contains("Basic a3ViZWNsYXc6dG9rLTEyMw=="), "{head}");
    }
}

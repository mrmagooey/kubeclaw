//! Conformance test (architecture spec §12): drives the real, built
//! `kubeclaw-channel-web` binary against `conformance/channel`'s own generic
//! `run_channel_suite_on` harness -- the same one `channel-http`/
//! `channel-irc`/`channel-matrix` are checked against -- through a fake
//! broker standing in for the token-exchange proxy.
//!
//! Modelled on `reference/channel-irc/tests/conformance.rs`'s single-test
//! shape: two real, distinct messages, spaced apart in time, is everything
//! the shared suite's 7 checks need (see that file's doc comment for the
//! per-check reasoning; it applies unchanged here).
//!
//! What's different about driving channel-web specifically: this adapter's
//! only inbound-producing surface is `/message`, gated behind an OIDC
//! Authorization Code + PKCE dance (`/login` -> `/callback`) rather than a
//! bare POST or an IRC line. The minimum fake this needs is *not* a real
//! IdP: `/login`'s 302 to `oidc_authorize_url` is the browser's own hop
//! (never this process's egress, see `main.rs`'s module doc comment) and is
//! never followed here -- this test only reads the `state` off its
//! `Location` header, exactly as a real browser redirected back by a real
//! IdP would hand it to `/callback`. The one real fake needed is the
//! broker's token-exchange endpoint (`KUBECLAW_BROKER_TOKEN_URL`), which
//! `exchange_code_for_id_token` actually calls -- stood in here with
//! `wiremock`, same as this crate's own `exchange_sends_the_verifier_...`
//! unit test already does.
//!
//! No TLS fake is needed (unlike channel-irc's `rcgen`-backed Ergo
//! stand-in): this adapter's own HTTP surface has no TLS requirement,
//! matching channel-http's reference conformance test.

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use kubeclaw_conformance_channel::run_channel_suite_on;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::{Child, Command};
use wiremock::matchers::{method, path as path_matcher};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Comfortably above the adapter's own gRPC reconnect backoff
/// (`MIN_BACKOFF`, 500ms in `src/main.rs`) -- the only source of truth
/// available here for "how long is enough" (same reasoning as
/// channel-matrix's `SECOND_MESSAGE_DELAY` / channel-irc's
/// `SECOND_MESSAGE_DELAY`).
const SECOND_MESSAGE_DELAY: Duration = Duration::from_secs(2);

fn channel_web_binary() -> PathBuf {
    let status = std::process::Command::new(env!("CARGO"))
        .args(["build", "-p", "kubeclaw-channel-web"])
        .status()
        .expect("failed to invoke `cargo build -p kubeclaw-channel-web`");
    assert!(status.success(), "building channel-web failed");

    let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.pop(); // reference/
    path.pop(); // workspace root
    path.push("target/debug/kubeclaw-channel-web");
    assert!(
        path.exists(),
        "expected channel-web binary at {path:?}; did the package name change?"
    );
    path
}

/// Reads the adapter's first stdout line -- its startup contract
/// (`KUBECLAW_HTTP_BOUND=<addr>`, printed once before it starts serving,
/// identical to channel-http's) -- to learn the real address it bound. The
/// adapter is spawned with `KUBECLAW_HTTP_BIND=127.0.0.1:0` so the OS
/// assigns the port; a child process has no other way to report it back
/// across the process boundary with no bind/close/rebind-by-number race.
async fn read_bound_addr(adapter: &mut Child) -> std::net::SocketAddr {
    let stdout = adapter.stdout.take().expect("adapter stdout was piped");
    let mut lines = BufReader::new(stdout).lines();
    let line = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
        .await
        .expect("channel-web printed no KUBECLAW_HTTP_BOUND line within 5s")
        .expect("reading channel-web stdout failed")
        .expect("channel-web stdout closed before printing its bound address");
    let addr = line
        .strip_prefix("KUBECLAW_HTTP_BOUND=")
        .unwrap_or_else(|| panic!("expected adapter's first stdout line to be KUBECLAW_HTTP_BOUND=<addr>, got {line:?}"));
    addr.trim()
        .parse()
        .unwrap_or_else(|e| panic!("adapter reported an unparseable bound address {addr:?}: {e}"))
}

async fn wait_for_healthy(client: &reqwest::Client, url: &str) {
    for _ in 0..50 {
        if let Ok(r) = client
            .get(url)
            .timeout(Duration::from_millis(500))
            .send()
            .await
        {
            if r.status().is_success() {
                return;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("channel-web never became healthy at {url}");
}

/// Extracts the `state` query parameter off a `/login` redirect's `Location`
/// header -- standing in for the browser hop to the real IdP and back,
/// which this test never performs (see this file's module doc comment).
fn extract_state(location: &str) -> String {
    let (_, query) = location
        .split_once('?')
        .unwrap_or_else(|| panic!("/login redirect carried no query string: {location:?}"));
    form_urlencoded::parse(query.as_bytes())
        .into_owned()
        .find(|(k, _)| k == "state")
        .map(|(_, v)| v)
        .unwrap_or_else(|| panic!("/login redirect carried no state param: {location:?}"))
}

/// Drives one full `/login` -> `/callback` round trip and returns the
/// resulting `id_token` -- the real protocol path a browser-driven OIDC
/// login takes, minus the actual IdP hop (see module doc comment).
async fn login_and_get_id_token(
    client: &reqwest::Client,
    base: &str,
    conversation: &str,
) -> String {
    let login_resp = client
        .get(format!("{base}/login?conversation={conversation}"))
        .send()
        .await
        .expect("GET /login");
    assert!(
        login_resp.status().is_redirection(),
        "/login must redirect to the IdP: {}",
        login_resp.status()
    );
    let location = login_resp
        .headers()
        .get(reqwest::header::LOCATION)
        .expect("/login response must carry a Location header")
        .to_str()
        .expect("Location header must be valid UTF-8")
        .to_string();
    let state = extract_state(&location);

    let callback_resp = client
        .get(format!(
            "{base}/callback?code=conformance-auth-code&state={state}"
        ))
        .send()
        .await
        .expect("GET /callback");
    assert!(
        callback_resp.status().is_success(),
        "/callback should succeed once the broker hands back an id_token: {}",
        callback_resp.status()
    );
    let body: serde_json::Value = callback_resp.json().await.expect("/callback response body");
    body["id_token"]
        .as_str()
        .unwrap_or_else(|| panic!("/callback response carried no id_token: {body:?}"))
        .to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn channel_web_conforms_to_the_shared_protocol_suite() {
    let adapter_bin = channel_web_binary();

    // ---- fake broker standing in for the token-exchange proxy ----
    let broker = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path_matcher("/oidc-token/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id_token": "conformance-id-token",
        })))
        .mount(&broker)
        .await;

    // ---- fake coordinator: the shared conformance harness ----
    let harness_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port for the fake coordinator");
    let harness_addr = harness_listener
        .local_addr()
        .expect("listener has a local addr");
    let suite = tokio::spawn(run_channel_suite_on(harness_listener));

    let cred_dir = tempfile::tempdir().expect("tempdir");
    let credential_path = cred_dir.path().join("credential");
    std::fs::write(&credential_path, "conformance-test-credential").unwrap();
    let broker_token_path = cred_dir.path().join("broker-token");
    std::fs::write(&broker_token_path, "conformance-broker-token").unwrap();

    // ---- the adapter under test ----
    let mut adapter = Command::new(&adapter_bin)
        .env(
            "KUBECLAW_COORDINATOR_ADDR",
            format!("http://{harness_addr}"),
        )
        .env("KUBECLAW_CHANNEL_INSTANCE_ID", "web-conformance")
        .env("KUBECLAW_CHANNEL_CREDENTIAL_FILE", &credential_path)
        .env("KUBECLAW_HTTP_BIND", "127.0.0.1:0")
        // Never actually contacted by this process -- only ever redirected
        // to by the (never-followed) browser hop. See extract_state.
        .env(
            "KUBECLAW_OIDC_AUTHORIZE_URL",
            "https://idp.example.invalid/authorize",
        )
        .env("KUBECLAW_OIDC_CLIENT_ID", "kubeclaw-web-conformance")
        .env(
            "KUBECLAW_OIDC_REDIRECT_URI",
            "https://web.example.invalid/callback",
        )
        .env(
            "KUBECLAW_BROKER_TOKEN_URL",
            format!("{}/oidc-token/token", broker.uri()),
        )
        .env("KUBECLAW_BROKER_TOKEN_FILE", &broker_token_path)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn channel-web adapter");

    let http_addr = read_bound_addr(&mut adapter).await;
    let base = format!("http://{http_addr}");

    // redirect::Policy::none(): this test needs the raw Location header off
    // /login's 302, not for the client to actually follow it to the (fake,
    // unresolvable) IdP host.
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("reqwest client");

    wait_for_healthy(&client, &format!("{base}/healthz")).await;

    let id_token = login_and_get_id_token(&client, &base, "conv-conformance").await;
    let auth_header = format!("Bearer {id_token}");

    // Message A -- triggers the harness's forced mid-turn drop (check 5).
    // This adapter's SSE response for this turn never completes (only
    // OutboundStart arrives, never OutboundEnd), so the request is fired
    // with a short client-side timeout and its outcome discarded, exactly
    // like conformance/channel/tests/reference_adapter.rs's turn 1.
    let _ = client
        .post(format!("{base}/message"))
        .header(reqwest::header::AUTHORIZATION, &auth_header)
        .json(&serde_json::json!({
            "conversation": "conv-a",
            "text": "message A",
            "idempotency_key": "web-conformance-a",
        }))
        .timeout(Duration::from_secs(2))
        .send()
        .await;

    // Give the adapter time to notice the drop and reconnect/re-register
    // before message B.
    tokio::time::sleep(SECOND_MESSAGE_DELAY).await;
    wait_for_healthy(&client, &format!("{base}/healthz")).await;

    // Message B -- a fresh idempotency key, delivered after the gRPC link
    // has had time to reconnect and re-register. Its round trip (Inbound
    // in, OutboundStart+OutboundEnd back, a real SSE `done` event) is what
    // decides check 3 (feature_negotiation_honoured) and, together with
    // message A's key never repeating, check 4 (idempotency_dedup).
    let resp = client
        .post(format!("{base}/message"))
        .header(reqwest::header::AUTHORIZATION, &auth_header)
        .json(&serde_json::json!({
            "conversation": "conv-b",
            "text": "message B",
            "idempotency_key": "web-conformance-b",
        }))
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .expect("message B request");
    assert!(
        resp.status().is_success(),
        "message B should succeed: {}",
        resp.status()
    );

    let _ = adapter.kill().await;

    let report = suite
        .await
        .expect("run_channel_suite_on panicked")
        .expect("run_channel_suite_on returned an error");

    assert!(
        report.failed.is_empty(),
        "shared conformance suite findings: {:#?}",
        report.failed
    );
}

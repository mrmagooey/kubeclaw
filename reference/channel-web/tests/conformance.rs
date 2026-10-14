//! Conformance test (architecture spec §12): drives the real, built
//! `kubeclaw-channel-web` binary against `conformance/channel`'s own generic
//! `run_channel_suite_with` harness -- the same one `channel-http`/
//! `channel-irc`/`channel-matrix` are checked against -- through a fake
//! broker standing in for the token-exchange proxy.
//!
//! Modelled on `reference/channel-irc/tests/conformance.rs`'s single-test
//! shape, driven through the harness's trigger API: the harness asks for the
//! first message (cut off on purpose), the resend of it with the same
//! idempotency key, a second fresh message and an oversize one, and returns
//! as soon as the shared suite's 8 checks plus this adapter's scheme check
//! (`oidc_jwt`: every Inbound carries the ID token in `signed_payload`) are
//! decided (see that file's doc comment for the per-check reasoning).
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
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kubeclaw_conformance_channel::{run_channel_suite_with, Scheme, TriggerStep};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::{Child, Command};
use wiremock::matchers::{method, path as path_matcher};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// What the trigger observed from the adapter's HTTP surface; asserted after the suite returns.
#[derive(Default)]
struct Seen {
    b_status: Option<reqwest::StatusCode>,
    oversize_status: Option<reqwest::StatusCode>,
}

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
    // Everything the trigger needs from the adapter's HTTP surface, published once it is logged in.
    let (ready_tx, ready_rx) = tokio::sync::watch::channel(None::<(String, String)>);
    let seen: Arc<Mutex<Seen>> = Arc::default();
    let trigger_seen = seen.clone();
    let trigger_client = reqwest::Client::new();
    let suite = tokio::spawn(run_channel_suite_with(
        harness_listener,
        Scheme::OidcJwt,
        move |step| {
            let client = trigger_client.clone();
            let seen = trigger_seen.clone();
            let mut ready = ready_rx.clone();
            async move {
                let (base, auth_header) = ready
                    .wait_for(Option::is_some)
                    .await
                    .unwrap()
                    .clone()
                    .unwrap();
                let send =
                    |conversation: &'static str, text: String, key: &'static str, timeout: u64| {
                        let (client, base, auth_header) =
                            (client.clone(), base.clone(), auth_header.clone());
                        async move {
                            client
                                .post(format!("{base}/message"))
                                .header(reqwest::header::AUTHORIZATION, &auth_header)
                                .json(&serde_json::json!({
                                    "conversation": conversation,
                                    "text": text,
                                    "idempotency_key": key,
                                }))
                                .timeout(Duration::from_secs(timeout))
                                .send()
                                .await
                        }
                    };
                match step {
                    // Message A -- cut off by the harness (check 5). This adapter's SSE response for
                    // this turn never completes, so the request has a short client-side timeout and
                    // its outcome is discarded. The resend is the caller's retry with the same key.
                    TriggerStep::FirstMessage => {
                        let _ = send("conv-a", "message A".into(), "web-conformance-a", 2).await;
                        true
                    }
                    TriggerStep::ResendForcedDrop => {
                        let _ = send("conv-a", "message A".into(), "web-conformance-a", 5).await;
                        true
                    }
                    // Message B -- a fresh idempotency key; its round trip (Inbound in,
                    // OutboundStart+OutboundEnd back, a real SSE `done` event) decides check 3.
                    TriggerStep::SecondMessage => {
                        let resp = send("conv-b", "message B".into(), "web-conformance-b", 5)
                            .await
                            .expect("message B request");
                        seen.lock().unwrap().b_status = Some(resp.status());
                        true
                    }
                    // Over the adapter's declared limit: it must refuse it itself (check 6).
                    TriggerStep::Oversize { min_bytes } => {
                        let resp =
                            send("conv-big", "x".repeat(min_bytes), "web-conformance-big", 5)
                                .await
                                .expect("oversize request");
                        let status = resp.status();
                        seen.lock().unwrap().oversize_status = Some(status);
                        status == reqwest::StatusCode::PAYLOAD_TOO_LARGE
                    }
                }
            }
        },
    ));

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

    ready_tx
        .send(Some((base.clone(), auth_header.clone())))
        .unwrap();

    let report = suite
        .await
        .expect("run_channel_suite_with panicked")
        .expect("run_channel_suite_with returned an error");
    let _ = adapter.kill().await;

    let seen = seen.lock().unwrap();
    assert!(
        seen.b_status.expect("message B was sent").is_success(),
        "message B should succeed: {:?}",
        seen.b_status
    );
    assert_eq!(
        seen.oversize_status,
        Some(reqwest::StatusCode::PAYLOAD_TOO_LARGE)
    );
    assert!(
        report.failed.is_empty() && report.undecided.is_empty(),
        "shared conformance suite findings: failed={:#?} undecided={:#?}",
        report.failed,
        report.undecided
    );
    assert!(
        report
            .passed
            .iter()
            .any(|p| p == "oidc_jwt_signed_payload_present"),
        "every Inbound must carry the ID token: {report:#?}"
    );
}

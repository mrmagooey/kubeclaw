//! Proxy + real fixture upstream, in process (spec §6 "Integration").

use std::future::IntoFuture;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use capability_auth_proxy::fixture::{self, FixtureState};
use capability_auth_proxy::proxy::{
    load_keys_until_ready, router, ProxyConfig, ProxyState, BODY_LIMIT,
};
use futures_util::StreamExt;
use kubeclaw_capability_sdk::KeyRing;
use serde_json::{json, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const AUD: &str = "authproxy";

struct Rig {
    proxy: SocketAddr,
    fixture: Arc<FixtureState>,
    proxy_token_file: PathBuf,
    fixture_token_file: PathBuf,
    ring: KeyRing,
    _keys: MockServer,
    _dir: tempfile::TempDir,
}

impl Rig {
    async fn new() -> Rig {
        Rig::with_upstream(None).await
    }

    /// `upstream_override`: use this upstream URL instead of the fixture.
    async fn with_upstream(upstream_override: Option<String>) -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let proxy_token_file = dir.path().join("proxy-token");
        let fixture_token_file = dir.path().join("fixture-token");
        std::fs::write(&proxy_token_file, "up-token\n").unwrap();
        std::fs::write(&fixture_token_file, "up-token\n").unwrap();

        let ring = KeyRing::generate("k1");
        let keys = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/keys"))
            .respond_with(ResponseTemplate::new(200).set_body_json(ring.verifying_only()))
            .mount(&keys)
            .await;

        let fixture = FixtureState::new(fixture_token_file.clone());
        let fl = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let faddr = fl.local_addr().unwrap();
        tokio::spawn(axum::serve(fl, fixture::router(fixture.clone())).into_future());

        let upstream_url = upstream_override.unwrap_or_else(|| format!("http://{faddr}/mcp"));
        let state = ProxyState::new(ProxyConfig {
            broker_url: keys.uri(),
            capability_name: AUD.into(),
            upstream_url,
            upstream_token_file: proxy_token_file.clone(),
            timeout: Duration::from_secs(5),
            bind: "127.0.0.1:0".into(),
        });
        load_keys_until_ready(state.clone()).await;
        let pl = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = pl.local_addr().unwrap();
        tokio::spawn(axum::serve(pl, router(state)).into_future());

        let h = reqwest::get(format!("http://{proxy}/healthz")).await.unwrap();
        assert_eq!(h.status(), 200);
        Rig {
            proxy,
            fixture,
            proxy_token_file,
            fixture_token_file,
            ring,
            _keys: keys,
            _dir: dir,
        }
    }

    fn url(&self) -> String {
        format!("http://{}/mcp", self.proxy)
    }

    fn token(&self) -> String {
        self.ring
            .mint_identity("u1", "chan", "conv", AUD, Duration::from_secs(60))
            .unwrap()
    }
}

async fn post(
    rig: &Rig,
    body: Value,
    token: Option<&str>,
    extra: &[(&str, &str)],
) -> reqwest::Response {
    let mut r = reqwest::Client::new()
        .post(rig.url())
        .header("content-type", "application/json")
        .json(&body);
    if let Some(t) = token {
        r = r.header("authorization", format!("Bearer {t}"));
    }
    for (k, v) in extra {
        r = r.header(*k, *v);
    }
    r.send().await.unwrap()
}

fn whoami_call() -> Value {
    json!({"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"whoami"}})
}

fn init() -> Value {
    json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}})
}

fn text_of(v: &Value) -> String {
    v["result"]["content"][0]["text"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn full_mcp_session_through_the_proxy_json() {
    let rig = Rig::new().await;
    let t = rig.token();
    let r = post(&rig, init(), Some(&t), &[]).await;
    assert_eq!(r.status(), 200);
    let sid = r.headers()["mcp-session-id"].to_str().unwrap().to_string();
    assert!(!sid.is_empty());
    assert_eq!(rig.fixture.requests(), 1);

    let note = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
    let r = post(&rig, note, Some(&t), &[("mcp-session-id", &sid)]).await;
    assert_eq!(r.status(), 202);
    assert!(r.text().await.unwrap().is_empty());

    let list = json!({"jsonrpc":"2.0","id":2,"method":"tools/list"});
    let r = post(&rig, list, Some(&t), &[("mcp-session-id", &sid)]).await;
    assert_eq!(r.status(), 200);
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["result"]["tools"][0]["name"], "whoami");

    let r = post(
        &rig,
        whoami_call(),
        Some(&t),
        &[("mcp-session-id", &sid), ("accept", "application/json")],
    )
    .await;
    assert_eq!(r.status(), 200);
    let v: Value = r.json().await.unwrap();
    assert!(
        text_of(&v).starts_with("upstream_auth=Bearer up-token kubeclaw_headers=none"),
        "{v}"
    );
    assert_eq!(rig.fixture.requests(), 4);
}

#[tokio::test]
async fn tools_call_over_sse() {
    let rig = Rig::new().await;
    let t = rig.token();
    let r = post(
        &rig,
        whoami_call(),
        Some(&t),
        &[("accept", "application/json, text/event-stream")],
    )
    .await;
    assert_eq!(r.status(), 200);
    assert!(r.headers()["content-type"]
        .to_str()
        .unwrap()
        .starts_with("text/event-stream"));
    let body = r.text().await.unwrap();
    let line = body.lines().find(|l| l.starts_with("data: ")).unwrap();
    let v: Value = serde_json::from_str(&line["data: ".len()..]).unwrap();
    assert!(
        text_of(&v).starts_with("upstream_auth=Bearer up-token kubeclaw_headers=none"),
        "{body}"
    );
    assert_eq!(rig.fixture.requests(), 1);
}

#[tokio::test]
async fn no_kubeclaw_or_ambient_header_reaches_upstream() {
    let rig = Rig::new().await;
    let t = rig.token();
    let r = post(
        &rig,
        whoami_call(),
        Some(&t),
        &[
            ("x-kubeclaw-delegation", "secret-delegation"),
            ("x-kubeclaw-other", "1"),
            ("cookie", "sid=abc"),
            ("origin", "http://evil.example"),
        ],
    )
    .await;
    assert_eq!(r.status(), 200);
    let v: Value = r.json().await.unwrap();
    let text = text_of(&v);
    assert!(
        text.starts_with("upstream_auth=Bearer up-token kubeclaw_headers=none"),
        "{text}"
    );
    // belt-and-braces; the real header check is `upstream_receives_only_allowlisted_headers`
    assert!(!text.contains(&t));
    assert_eq!(rig.fixture.requests(), 1);
}

#[tokio::test]
async fn session_delete_passes_through() {
    let rig = Rig::new().await;
    let t = rig.token();
    let r = post(&rig, init(), Some(&t), &[]).await;
    let sid = r.headers()["mcp-session-id"].to_str().unwrap().to_string();
    let c = reqwest::Client::new();
    let del = || {
        c.delete(rig.url())
            .header("authorization", format!("Bearer {t}"))
            .header("mcp-session-id", &sid)
            .send()
    };
    assert_eq!(del().await.unwrap().status(), 200);
    assert_eq!(del().await.unwrap().status(), 404);
    assert_eq!(rig.fixture.requests(), 3);
}

#[tokio::test]
async fn get_is_forwarded_and_405_passes_through() {
    let rig = Rig::new().await;
    let t = rig.token();
    let r = reqwest::Client::new()
        .get(rig.url())
        .header("authorization", format!("Bearer {t}"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 405);
    assert_eq!(rig.fixture.requests(), 1);
}

#[tokio::test]
async fn upstream_status_is_forwarded_verbatim() {
    let rig = Rig::new().await;
    std::fs::write(&rig.proxy_token_file, "wrong\n").unwrap();
    let r = post(&rig, whoami_call(), Some(&rig.token()), &[]).await;
    assert_eq!(r.status(), 401);
    assert_eq!(rig.fixture.requests(), 1);
}

#[tokio::test]
async fn bad_tokens_never_reach_upstream() {
    let rig = Rig::new().await;
    let wrong_aud = rig
        .ring
        .mint_identity("u1", "chan", "conv", "other-cap", Duration::from_secs(60))
        .unwrap();
    let foreign = KeyRing::generate("k1")
        .mint_identity("u1", "chan", "conv", AUD, Duration::from_secs(60))
        .unwrap();
    for t in [None, Some("garbage"), Some(wrong_aud.as_str()), Some(foreign.as_str())] {
        let r = post(&rig, whoami_call(), t, &[]).await;
        assert_eq!(r.status(), 401, "token {t:?}");
    }
    assert_eq!(rig.fixture.requests(), 0);
}

#[tokio::test]
async fn probe_token_reaches_upstream() {
    let rig = Rig::new().await;
    let t = rig
        .ring
        .mint_probe_identity(AUD, Duration::from_secs(60))
        .unwrap();
    let r = post(&rig, init(), Some(&t), &[]).await;
    assert_eq!(r.status(), 200);
    assert_eq!(rig.fixture.requests(), 1);
}

#[tokio::test]
async fn missing_or_empty_credential_is_503_and_not_forwarded() {
    let rig = Rig::new().await;
    let t = rig.token();
    std::fs::remove_file(&rig.proxy_token_file).unwrap();
    let r = post(&rig, whoami_call(), Some(&t), &[]).await;
    assert_eq!(r.status(), 503);
    assert_eq!(r.text().await.unwrap(), "upstream credential unavailable");
    std::fs::write(&rig.proxy_token_file, "\n").unwrap();
    let r = post(&rig, whoami_call(), Some(&t), &[]).await;
    assert_eq!(r.status(), 503);
    assert_eq!(rig.fixture.requests(), 0);
}

#[tokio::test]
async fn rotation_takes_effect_on_the_next_request() {
    let rig = Rig::new().await;
    let t = rig.token();
    let r = post(&rig, whoami_call(), Some(&t), &[]).await;
    assert!(text_of(&r.json().await.unwrap()).contains("Bearer up-token"));
    std::fs::write(&rig.proxy_token_file, "rotated\n").unwrap();
    std::fs::write(&rig.fixture_token_file, "rotated\n").unwrap();
    let r = post(&rig, whoami_call(), Some(&t), &[]).await;
    assert_eq!(r.status(), 200);
    assert!(text_of(&r.json().await.unwrap()).starts_with("upstream_auth=Bearer rotated "));
    assert_eq!(rig.fixture.requests(), 2);
}

#[tokio::test]
async fn oversized_body_is_413_and_not_forwarded() {
    let rig = Rig::new().await;
    let r = reqwest::Client::new()
        .post(rig.url())
        .header("authorization", format!("Bearer {}", rig.token()))
        .body(vec![b'a'; BODY_LIMIT + 1])
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 413);
    assert_eq!(rig.fixture.requests(), 0);
}

#[tokio::test]
async fn upstream_down_is_502() {
    // A socket that is bound but never listens: connecting is refused, and nothing else can be given the port while it is held
    // (a dropped listener frees the port, and a parallel test's fixture may be bound to it by the time the proxy connects).
    let closed = tokio::net::TcpSocket::new_v4().unwrap();
    closed.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let port = closed.local_addr().unwrap().port();
    let rig = Rig::with_upstream(Some(format!("http://127.0.0.1:{port}/mcp"))).await;
    let r = post(&rig, whoami_call(), Some(&rig.token()), &[]).await;
    assert_eq!(r.status(), 502);
    assert_eq!(rig.fixture.requests(), 0);
    drop(closed);
}

#[tokio::test]
async fn fixture_alone_rejects_the_kubeclaw_jwt() {
    let rig = Rig::new().await;
    // Talk to the fixture directly: it must not accept the KubeClaw identity token.
    let fl = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let faddr = fl.local_addr().unwrap();
    tokio::spawn(axum::serve(fl, fixture::router(rig.fixture.clone())).into_future());
    let r = reqwest::Client::new()
        .post(format!("http://{faddr}/mcp"))
        .header("authorization", format!("Bearer {}", rig.token()))
        .json(&whoami_call())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    assert_eq!(rig.fixture.requests(), 1);
}

#[tokio::test]
async fn sse_is_streamed_not_buffered() {
    use axum::body::{Body, Bytes};
    use axum::http::header::CONTENT_TYPE;
    let app = axum::Router::new().route(
        "/mcp",
        axum::routing::post(|| async {
            let st = futures_util::stream::unfold(0usize, |i| async move {
                if i >= 2 {
                    return None;
                }
                if i == 1 {
                    tokio::time::sleep(Duration::from_secs(3)).await;
                }
                Some((
                    Ok::<_, std::io::Error>(Bytes::from(format!("data: event{}\n\n", i + 1))),
                    i + 1,
                ))
            });
            ([(CONTENT_TYPE, "text/event-stream")], Body::from_stream(st))
        }),
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", l.local_addr().unwrap());
    tokio::spawn(axum::serve(l, app).into_future());

    let rig = Rig::with_upstream(Some(url)).await;
    // One deadline from send to first chunk: a buffering proxy would only
    // answer after upstream's 3 s pause, headers included.
    let token = rig.token();
    let first = tokio::time::timeout(Duration::from_millis(1500), async {
        let r = post(
            &rig,
            whoami_call(),
            Some(&token),
            &[("accept", "text/event-stream")],
        )
        .await;
        assert_eq!(r.status(), 200);
        r.bytes_stream().next().await.unwrap().unwrap()
    })
    .await
    .expect("first chunk must arrive before upstream's 3s pause");
    assert_eq!(&first[..], b"data: event1\n\n");
}

#[tokio::test]
async fn upstream_receives_only_allowlisted_headers() {
    use std::sync::Mutex;
    let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(vec![]));
    let rec = seen.clone();
    let app = axum::Router::new().route(
        "/mcp",
        axum::routing::post(move |h: axum::http::HeaderMap| {
            let rec = rec.clone();
            async move {
                *rec.lock().unwrap() = h
                    .iter()
                    .map(|(k, v)| (k.as_str().to_string(), v.to_str().unwrap().to_string()))
                    .collect();
                "ok"
            }
        }),
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", l.local_addr().unwrap());
    tokio::spawn(axum::serve(l, app).into_future());

    let rig = Rig::with_upstream(Some(url)).await;
    let r = post(
        &rig,
        whoami_call(),
        Some(&rig.token()),
        &[
            ("accept", "application/json"),
            ("mcp-session-id", "s1"),
            ("cookie", "sid=abc"),
            ("origin", "http://evil.example"),
            ("host", "attacker.example"),
            ("x-kubeclaw-delegation", "d"),
            ("x-kubeclaw-other", "o"),
            ("connection", "keep-alive"),
        ],
    )
    .await;
    assert_eq!(r.status(), 200);
    let got = seen.lock().unwrap().clone();
    let mut names: Vec<&str> = got.iter().map(|(k, _)| k.as_str()).collect();
    names.sort();
    // allowlisted names present + authorization + the transport headers the
    // upstream hop itself adds (host is the upstream's, not the caller's).
    assert_eq!(
        names,
        [
            "accept",
            "authorization",
            "content-length",
            "content-type",
            "host",
            "mcp-session-id"
        ],
        "{got:?}"
    );
    let get = |n: &str| got.iter().find(|(k, _)| k == n).unwrap().1.clone();
    assert_eq!(get("authorization"), "Bearer up-token");
    assert_ne!(get("host"), "attacker.example");
}

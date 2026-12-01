//! The auth sidecar: verify KubeClaw's identity token, swap in the upstream credential, forward to the MCP server.

use crate::credential::read_upstream_token;
use crate::headers::{downstream_response_headers, upstream_request_headers};
use axum::{
    body::Body,
    extract::{Request, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use futures_util::TryStreamExt;
use kubeclaw_capability_sdk::VerifyingKeyRing;
use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, RwLock};

pub const BODY_LIMIT: usize = 4 * 1024 * 1024;
/// Minimum gap between failure-triggered key refreshes (garbage tokens must not hammer the broker).
const MIN_REFRESH_INTERVAL: Duration = Duration::from_secs(10);

#[derive(Debug, Clone)]
pub struct ProxyConfig {
    pub broker_url: String,
    pub capability_name: String,
    pub upstream_url: String,
    pub upstream_token_file: PathBuf,
    pub timeout: Duration,
    pub bind: String,
}

impl ProxyConfig {
    pub fn from_env() -> anyhow::Result<ProxyConfig> {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    /// Pure core of `from_env`, so tests need not mutate the process environment.
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> anyhow::Result<ProxyConfig> {
        let req = |k: &str| get(k).ok_or_else(|| anyhow::anyhow!("{k} must be set"));
        let timeout = match get("PROXY_TIMEOUT_SECS") {
            Some(s) => s.parse::<u64>().map_err(|_| {
                anyhow::anyhow!("PROXY_TIMEOUT_SECS must be a whole number of seconds")
            })?,
            None => 120,
        };
        Ok(ProxyConfig {
            broker_url: req("KUBECLAW_BROKER_URL")?
                .trim_end_matches('/')
                .to_string(),
            capability_name: req("KUBECLAW_CAPABILITY_NAME")?,
            upstream_url: get("UPSTREAM_URL")
                .unwrap_or_else(|| "http://127.0.0.1:9090/mcp".to_string()),
            upstream_token_file: PathBuf::from(req("UPSTREAM_TOKEN_FILE")?),
            timeout: Duration::from_secs(timeout),
            bind: get("KUBECLAW_HTTP_BIND").unwrap_or_else(|| "0.0.0.0:8080".to_string()),
        })
    }
}

pub struct ProxyState {
    cfg: ProxyConfig,
    http: reqwest::Client,
    keys: RwLock<Option<VerifyingKeyRing>>,
    /// When the last failure-triggered refresh was attempted; held across the fetch (singleflight).
    last_refresh: Mutex<Option<Instant>>,
}

impl ProxyState {
    pub fn new(cfg: ProxyConfig) -> Arc<ProxyState> {
        let http = reqwest::Client::builder()
            // Not `.timeout`: that bounds the whole response and would cut long SSE streams.
            .connect_timeout(cfg.timeout)
            .read_timeout(cfg.timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("reqwest client");
        Arc::new(ProxyState {
            cfg,
            http,
            keys: RwLock::new(None),
            last_refresh: Mutex::new(None),
        })
    }

    pub async fn keys_loaded(&self) -> bool {
        self.keys.read().await.is_some()
    }

    async fn fetch_keys(&self) -> anyhow::Result<VerifyingKeyRing> {
        let resp = self
            .http
            .get(format!("{}/keys", self.cfg.broker_url))
            .timeout(Duration::from_secs(5))
            .send()
            .await?
            .error_for_status()?;
        Ok(resp.json::<VerifyingKeyRing>().await?)
    }

    /// Verify against the cached keys; on failure refetch once and retry once (an unknown `kid` after a rotation
    /// looks like a bad token until the refresh is tried).
    /// Ok(purpose of the verified token) (`Some("probe")`, `Some("lifecycle")`, or `None` for an ordinary token).
    async fn verify_with_refresh(&self, token: &str) -> Result<Option<String>, String> {
        let aud = &self.cfg.capability_name;
        if let Some(k) = self.keys.read().await.as_ref() {
            if let Ok(c) = k.verify_identity(token, aud) {
                return Ok(c.purpose);
            }
        }
        {
            let mut last = self.last_refresh.lock().await;
            if last.is_none_or(|t| t.elapsed() >= MIN_REFRESH_INTERVAL) {
                *last = Some(Instant::now());
                if let Ok(fresh) = self.fetch_keys().await {
                    *self.keys.write().await = Some(fresh);
                }
            }
        }
        match self.keys.read().await.as_ref() {
            Some(k) => k
                .verify_identity(token, aud)
                .map(|c| c.purpose)
                .map_err(|e| e.to_string()),
            None => Err("no keys".into()),
        }
    }
}

/// Retry `GET <broker>/keys` (1 s backoff doubling, capped 10 s) until a key set is stored.
pub async fn load_keys_until_ready(state: Arc<ProxyState>) {
    let mut delay = Duration::from_secs(1);
    loop {
        match state.fetch_keys().await {
            Ok(k) => {
                *state.keys.write().await = Some(k);
                tracing::info!("identity keys loaded");
                return;
            }
            Err(e) => tracing::warn!(error = %e, "identity key fetch failed; retrying"),
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(Duration::from_secs(10));
    }
}

/// The purpose fence (conformance C15/C16/C18): `verify_identity` accepts any `purpose`, so this proxy enforces it. A purposed token
/// is good for `initialize`, `notifications/*` and `tools/list`, and may `tools/call` only the hook(s) it is for: lifecycle -> the
/// lifecycle hooks, task_event -> the task completion hook (either spelling); a probe token, or any other purpose, calls no tool.
/// Fails closed: a non-empty body that is not JSON-RPC cannot be shown to be harmless.
const LIFECYCLE_HOOKS: [&str; 6] = [
    "kubeclaw/on_principal_disabled",
    "kubeclaw/on_principal_enabled",
    "kubeclaw/on_principal_erased",
    "kubeclaw.on_principal_disabled",
    "kubeclaw.on_principal_enabled",
    "kubeclaw.on_principal_erased",
];
const TASK_COMPLETE_HOOKS: [&str; 2] = ["kubeclaw/on_task_complete", "kubeclaw.on_task_complete"];

// A token with no purpose returns false here: it passes through to the upstream. Refusing purposeless tokens on a hook
// call is the UPSTREAM capability's job (guide 5m/5o); this proxy only fences purpose tokens off normal tools, so a copier
// owns the other half.
fn fenced_purpose_call(purpose: Option<&str>, body: &[u8]) -> bool {
    let Some(purpose) = purpose else { return false };
    if body.is_empty() {
        return false;
    }
    let allowed: &[&str] = match purpose {
        kubeclaw_capability_sdk::LIFECYCLE_PURPOSE => &LIFECYCLE_HOOKS,
        kubeclaw_capability_sdk::TASK_EVENT_PURPOSE => &TASK_COMPLETE_HOOKS,
        _ => &[],
    };
    let refused = |m: &serde_json::Value| {
        m["method"] == "tools/call" && !m["params"]["name"].as_str().is_some_and(|n| allowed.contains(&n))
    };
    match serde_json::from_slice::<serde_json::Value>(body) {
        Ok(serde_json::Value::Array(batch)) => batch.iter().any(refused),
        Ok(m) => refused(&m),
        Err(_) => true,
    }
}

fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
}

async fn healthz(State(s): State<Arc<ProxyState>>) -> Response {
    if s.keys_loaded().await {
        (StatusCode::OK, "ok").into_response()
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, "keys not loaded").into_response()
    }
}

async fn mcp(State(s): State<Arc<ProxyState>>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let (method, headers) = (parts.method, parts.headers);
    let Some(token) = bearer_token(&headers) else {
        return (
            StatusCode::UNAUTHORIZED,
            "missing Authorization: Bearer identity token",
        )
            .into_response();
    };
    if !s.keys_loaded().await {
        return (StatusCode::UNAUTHORIZED, "identity keys not loaded yet").into_response();
    }
    let purpose = match s.verify_with_refresh(token).await {
        Ok(p) => p,
        Err(why) => {
            tracing::warn!(reason = %why, "identity token rejected");
            return (StatusCode::UNAUTHORIZED, "identity token rejected").into_response();
        }
    };
    let upstream_token = match read_upstream_token(&s.cfg.upstream_token_file) {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(error = %e, "upstream credential unavailable");
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "upstream credential unavailable",
            )
                .into_response();
        }
    };
    // Read the body only after authentication, so unauthenticated callers cannot make us buffer 4 MiB.
    let Ok(body) = axum::body::to_bytes(body, BODY_LIMIT).await else {
        return (StatusCode::PAYLOAD_TOO_LARGE, "request body too large").into_response();
    };
    if fenced_purpose_call(purpose.as_deref(), &body) {
        tracing::warn!(?purpose, "probe/lifecycle token refused on tools/call");
        return (StatusCode::FORBIDDEN, "this token may not call tools").into_response();
    }
    let resp = s
        .http
        .request(method, &s.cfg.upstream_url)
        .headers(upstream_request_headers(&headers, &upstream_token))
        .body(body)
        .send()
        .await;
    let resp = match resp {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(error = %e, "upstream request failed");
            return (StatusCode::BAD_GATEWAY, "upstream unreachable").into_response();
        }
    };
    let status = resp.status();
    let resp_headers = downstream_response_headers(resp.headers());
    let mut out = Response::new(Body::from_stream(resp.bytes_stream().inspect_err(|e| {
        tracing::warn!(error = %e, "upstream body stream failed mid-response");
    })));
    *out.status_mut() = status;
    *out.headers_mut() = resp_headers;
    out
}

pub fn router(state: Arc<ProxyState>) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        // MCP streamable HTTP uses exactly GET (SSE), POST (messages) and DELETE (end session).
        // The 4 MiB cap is enforced in the handler, after authentication.
        .route("/mcp", get(mcp).post(mcp).delete(mcp))
        .with_state(state)
}

pub async fn serve(cfg: ProxyConfig) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind(&cfg.bind).await?;
    tracing::info!(bind = %cfg.bind, "capability-auth-proxy listening");
    let state = ProxyState::new(cfg);
    tokio::spawn(load_keys_until_ready(state.clone()));
    axum::serve(listener, router(state)).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Bytes;
    use kubeclaw_capability_sdk::KeyRing;
    use std::future::IntoFuture;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const AUD: &str = "cap-x";

    struct Harness {
        base: String,
        state: Arc<ProxyState>,
        _dir: tempfile::TempDir,
        token_file: PathBuf,
    }

    async fn keys_server(ring: &KeyRing) -> MockServer {
        let m = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/keys"))
            .respond_with(ResponseTemplate::new(200).set_body_json(ring.verifying_only()))
            .mount(&m)
            .await;
        m
    }

    async fn harness(broker: &str, upstream: &str, write_token: bool, load: bool) -> Harness {
        harness_t(broker, upstream, write_token, load, Duration::from_secs(5)).await
    }

    async fn harness_t(
        broker: &str,
        upstream: &str,
        write_token: bool,
        load: bool,
        timeout: Duration,
    ) -> Harness {
        let dir = tempfile::tempdir().unwrap();
        let token_file = dir.path().join("up-token");
        if write_token {
            std::fs::write(&token_file, "up-secret\n").unwrap();
        }
        let state = ProxyState::new(ProxyConfig {
            broker_url: broker.to_string(),
            capability_name: AUD.into(),
            upstream_url: upstream.into(),
            upstream_token_file: token_file.clone(),
            timeout,
            bind: "127.0.0.1:0".into(),
        });
        if load {
            load_keys_until_ready(state.clone()).await;
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(axum::serve(listener, router(state.clone())).into_future());
        Harness {
            base,
            state,
            _dir: dir,
            token_file,
        }
    }

    fn mint(ring: &KeyRing, aud: &str, ttl: Duration) -> String {
        ring.mint_identity("u1", "chan", "conv", aud, ttl).unwrap()
    }

    async fn post(h: &Harness, auth: Option<&str>) -> reqwest::Response {
        let mut r = reqwest::Client::new()
            .post(format!("{}/mcp", h.base))
            .body("{}");
        if let Some(a) = auth {
            r = r.header("authorization", a);
        }
        r.send().await.unwrap()
    }

    async fn status_with(h: &Harness, token: &str) -> (u16, String) {
        let r = post(h, Some(&format!("Bearer {token}"))).await;
        (r.status().as_u16(), r.text().await.unwrap())
    }

    const DEAD: &str = "http://127.0.0.1:1/mcp";

    #[tokio::test]
    async fn healthz_is_503_until_keys_load_then_200() {
        let ring = KeyRing::generate("k1");
        let broker = keys_server(&ring).await;
        let h = harness(&broker.uri(), DEAD, false, false).await;
        let r = reqwest::get(format!("{}/healthz", h.base)).await.unwrap();
        assert_eq!(r.status(), 503);
        assert_eq!(r.text().await.unwrap(), "keys not loaded");
        load_keys_until_ready(h.state.clone()).await;
        assert!(h.state.keys_loaded().await);
        let r = reqwest::get(format!("{}/healthz", h.base)).await.unwrap();
        assert_eq!(r.status(), 200);
        assert_eq!(r.text().await.unwrap(), "ok");
    }

    #[tokio::test]
    async fn missing_token_is_401() {
        let ring = KeyRing::generate("k1");
        let broker = keys_server(&ring).await;
        let h = harness(&broker.uri(), DEAD, true, true).await;
        let r = post(&h, None).await;
        assert_eq!(r.status(), 401);
        assert_eq!(
            r.text().await.unwrap(),
            "missing Authorization: Bearer identity token"
        );
    }

    #[tokio::test]
    async fn non_canonical_bearer_scheme_is_rejected() {
        let ring = KeyRing::generate("k1");
        let broker = keys_server(&ring).await;
        let h = harness(&broker.uri(), DEAD, true, true).await;
        let t = mint(&ring, AUD, Duration::from_secs(60));
        let r = post(&h, Some(&format!("bearer {t}"))).await;
        assert_eq!(r.status(), 401);
        assert_eq!(
            r.text().await.unwrap(),
            "missing Authorization: Bearer identity token"
        );
        let r = post(&h, Some(&format!("Bearer  {t}"))).await;
        assert_eq!(r.status(), 401);
        assert_eq!(r.text().await.unwrap(), "identity token rejected");
    }

    #[tokio::test]
    async fn bad_tokens_are_401() {
        let ring = KeyRing::generate("k1");
        let broker = keys_server(&ring).await;
        let h = harness(&broker.uri(), DEAD, true, true).await;
        let other = KeyRing::generate("k1");
        for t in [
            mint(&ring, "other", Duration::from_secs(60)),
            mint(&other, AUD, Duration::from_secs(60)),
            "not.a.jwt".to_string(),
        ] {
            assert_eq!(
                status_with(&h, &t).await,
                (401, "identity token rejected".into())
            );
        }
    }

    #[tokio::test]
    async fn expired_is_401() {
        let ring = KeyRing::generate("k1");
        let broker = keys_server(&ring).await;
        let h = harness(&broker.uri(), DEAD, true, true).await;
        let t = mint(&ring, AUD, Duration::from_secs(1));
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(
            status_with(&h, &t).await,
            (401, "identity token rejected".into())
        );
    }

    #[tokio::test]
    async fn probe_token_is_accepted() {
        let ring = KeyRing::generate("k1");
        let broker = keys_server(&ring).await;
        let h = harness(&broker.uri(), DEAD, false, true).await;
        let t = ring
            .mint_probe_identity(AUD, Duration::from_secs(60))
            .unwrap();
        let (code, body) = status_with(&h, &t).await;
        assert_eq!(code, 503, "{body}");
        assert_eq!(body, "upstream credential unavailable");
    }

    async fn post_body(h: &Harness, token: &str, body: &str) -> (u16, String) {
        let r = reqwest::Client::new()
            .post(format!("{}/mcp", h.base))
            .header("authorization", format!("Bearer {token}"))
            .body(body.to_string())
            .send()
            .await
            .unwrap();
        (r.status().as_u16(), r.text().await.unwrap())
    }

    #[tokio::test]
    async fn fence_refuses_with_403_and_does_not_forward() {
        let ring = KeyRing::generate("k1");
        let broker = keys_server(&ring).await;
        let up = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
            .mount(&up)
            .await;
        let h = harness(&broker.uri(), &format!("{}/mcp", up.uri()), true, true).await;
        let ttl = Duration::from_secs(60);
        let probe = ring.mint_probe_identity(AUD, ttl).unwrap();
        let life = ring.mint_lifecycle_identity(AUD, ttl).unwrap();
        let normal = mint(&ring, AUD, ttl);
        let call = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"x"}}"#;
        let batch = format!("[{call}]");
        for t in [&probe, &life] {
            for b in [call, batch.as_str(), "not json"] {
                assert_eq!(post_body(&h, t, b).await.0, 403, "{b}");
            }
            // initialize, tools/list, a notification and an empty body (DELETE-like) still pass through
            for m in ["initialize", "tools/list", "notifications/initialized"] {
                let b = format!(r#"{{"jsonrpc":"2.0","id":1,"method":"{m}"}}"#);
                assert_eq!(post_body(&h, t, &b).await.0, 200, "{m}");
            }
            assert_eq!(post_body(&h, t, "").await.0, 200);
        }
        assert_eq!(
            post_body(&h, &normal, call).await.0,
            200,
            "ordinary token still calls tools"
        );
        // A lifecycle token may call a reserved hook name, a probe token may not, and a mixed batch is refused.
        let hook = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"kubeclaw/on_principal_erased"}}"#;
        assert_eq!(
            post_body(&h, &life, hook).await.0,
            200,
            "lifecycle token reaches a hook"
        );
        let dotted = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"kubeclaw.on_principal_erased"}}"#;
        assert_eq!(
            post_body(&h, &life, dotted).await.0,
            200,
            "lifecycle token reaches a dotted hook"
        );
        assert_eq!(post_body(&h, &probe, dotted).await.0, 403);
        assert_eq!(
            post_body(&h, &probe, hook).await.0,
            403,
            "probe token never calls tools"
        );
        assert_eq!(
            post_body(&h, &life, &format!("[{hook},{call}]")).await.0,
            403
        );
        // Only the three lifecycle hooks, not any `kubeclaw/` name; a call naming no tool is refused too.
        let other =
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"kubeclaw/x"}}"#;
        assert_eq!(post_body(&h, &life, other).await.0, 403, "kubeclaw/x");
        let dotted_other =
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"kubeclaw.x"}}"#;
        assert_eq!(
            post_body(&h, &life, dotted_other).await.0,
            403,
            "kubeclaw.x"
        );
        let nameless = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{}}"#;
        assert_eq!(
            post_body(&h, &life, nameless).await.0,
            403,
            "no params.name"
        );
        assert_eq!(
            up.received_requests().await.unwrap().len(),
            3 * 2 + 2 + 1 + 1 + 1,
            "the fenced calls never reached the upstream"
        );
    }

    #[tokio::test]
    async fn each_purpose_reaches_only_its_own_hook() {
        let ring = KeyRing::generate("k1");
        let broker = keys_server(&ring).await;
        let up = MockServer::start().await;
        Mock::given(method("POST")).respond_with(ResponseTemplate::new(200).set_body_string("{}")).mount(&up).await;
        let h = harness(&broker.uri(), &format!("{}/mcp", up.uri()), true, true).await;
        let ttl = Duration::from_secs(60);
        let purposed = |p: &str| {
            ring.mint_identity_with_purpose("00000000-0000-4000-8000-000000000001", "c", "", AUD, &kubeclaw_capability_sdk::PrincipalClaims::default(), Some(p), ttl).unwrap()
        };
        let task = purposed("task_event");
        let other = purposed("other");
        let life = ring.mint_lifecycle_identity(AUD, ttl).unwrap();
        let call = |name: &str| format!(r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"{name}"}}}}"#);
        for hook in ["kubeclaw/on_task_complete", "kubeclaw.on_task_complete"] {
            assert_eq!(post_body(&h, &task, &call(hook)).await.0, 200, "task_event reaches {hook}");
            assert_eq!(post_body(&h, &life, &call(hook)).await.0, 403, "a lifecycle token does not reach {hook}");
        }
        for name in ["echo", "kubeclaw/on_principal_erased", "kubeclaw.x"] {
            assert_eq!(post_body(&h, &task, &call(name)).await.0, 403, "task_event must not reach {name}");
        }
        assert_eq!(post_body(&h, &life, &call("kubeclaw/on_principal_erased")).await.0, 200, "positive control: lifecycle keeps its own");
        assert_eq!(post_body(&h, &other, &call("echo")).await.0, 403, "an unknown purpose may call nothing");
        assert_eq!(post_body(&h, &other, &call("kubeclaw/on_task_complete")).await.0, 403);
        // non-tool methods still pass for a purposed token
        assert_eq!(post_body(&h, &task, r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#).await.0, 200);
    }

    #[tokio::test]
    async fn unknown_kid_refreshes_keys_once() {
        let a = KeyRing::generate("kA");
        let b = KeyRing::generate("kB");
        let m = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/keys"))
            .respond_with(ResponseTemplate::new(200).set_body_json(a.verifying_only()))
            .up_to_n_times(1)
            .mount(&m)
            .await;
        Mock::given(method("GET"))
            .and(path("/keys"))
            .respond_with(ResponseTemplate::new(200).set_body_json(b.verifying_only()))
            .expect(1)
            .mount(&m)
            .await;
        let h = harness(&m.uri(), DEAD, false, true).await;
        let t = mint(&b, AUD, Duration::from_secs(60));
        assert_eq!(status_with(&h, &t).await.0, 503);
        // Now cached: a second call does not refetch (expect(1) verified on drop).
        assert_eq!(status_with(&h, &t).await.0, 503);
    }

    #[tokio::test]
    async fn keys_not_loaded_is_401() {
        let ring = KeyRing::generate("k1");
        let broker = keys_server(&ring).await;
        let h = harness(&broker.uri(), DEAD, true, false).await;
        let t = mint(&ring, AUD, Duration::from_secs(60));
        assert_eq!(
            status_with(&h, &t).await,
            (401, "identity keys not loaded yet".into())
        );
    }

    #[tokio::test]
    async fn missing_credential_file_is_503() {
        let ring = KeyRing::generate("k1");
        let broker = keys_server(&ring).await;
        let h = harness(&broker.uri(), DEAD, false, true).await;
        let t = mint(&ring, AUD, Duration::from_secs(60));
        let (code, body) = status_with(&h, &t).await;
        assert_eq!(code, 503);
        assert_eq!(body, "upstream credential unavailable");
        assert!(!body.contains(&t));
    }

    #[tokio::test]
    async fn upstream_unreachable_is_502() {
        let ring = KeyRing::generate("k1");
        let broker = keys_server(&ring).await;
        let h = harness(&broker.uri(), DEAD, true, true).await;
        let t = mint(&ring, AUD, Duration::from_secs(60));
        assert_eq!(
            status_with(&h, &t).await,
            (502, "upstream unreachable".into())
        );
    }

    #[tokio::test]
    async fn valid_request_is_forwarded_with_swapped_credential() {
        let ring = KeyRing::generate("k1");
        let broker = keys_server(&ring).await;
        let up = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/mcp"))
            .and(header("authorization", "Bearer up-secret"))
            .and(header("mcp-session-id", "s1"))
            .respond_with(
                ResponseTemplate::new(201)
                    .insert_header("mcp-session-id", "s2")
                    .insert_header("set-cookie", "x=1")
                    .set_body_string("hello"),
            )
            .expect(1)
            .mount(&up)
            .await;
        let h = harness(&broker.uri(), &format!("{}/mcp", up.uri()), true, true).await;
        let t = mint(&ring, AUD, Duration::from_secs(60));
        let r = reqwest::Client::new()
            .post(format!("{}/mcp", h.base))
            .header("authorization", format!("Bearer {t}"))
            .header("mcp-session-id", "s1")
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 201);
        assert_eq!(r.headers()["mcp-session-id"], "s2");
        assert!(r.headers().get("set-cookie").is_none());
        assert_eq!(r.text().await.unwrap(), "hello");

        // Rotation takes effect without restart.
        std::fs::write(&h.token_file, "rotated").unwrap();
        up.reset().await;
        Mock::given(method("POST"))
            .and(header("authorization", "Bearer rotated"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&up)
            .await;
        let r = post(&h, Some(&format!("Bearer {t}"))).await;
        assert_eq!(r.status(), 200);
    }

    /// Upstream emitting `n` chunks `gap` apart; if `stall`, then hangs after the first chunk.
    async fn slow_upstream(n: usize, gap: Duration, stall: bool) -> String {
        use futures_util::stream::unfold;
        let app = Router::new().route(
            "/mcp",
            axum::routing::post(move || async move {
                let st = unfold(0usize, move |i| async move {
                    if i >= n {
                        return None;
                    }
                    if i > 0 {
                        tokio::time::sleep(if stall { Duration::from_secs(30) } else { gap }).await;
                    }
                    Some((
                        Ok::<_, std::io::Error>(Bytes::from(format!("c{i};"))),
                        i + 1,
                    ))
                });
                Body::from_stream(st)
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", l.local_addr().unwrap());
        tokio::spawn(axum::serve(l, app).into_future());
        url
    }

    #[tokio::test]
    async fn steady_stream_longer_than_timeout_is_not_cut() {
        let ring = KeyRing::generate("k1");
        let broker = keys_server(&ring).await;
        let up = slow_upstream(3, Duration::from_secs(1), false).await;
        let h = harness_t(&broker.uri(), &up, true, true, Duration::from_secs(2)).await;
        let t = mint(&ring, AUD, Duration::from_secs(60));
        let (code, body) = status_with(&h, &t).await;
        assert_eq!((code, body.as_str()), (200, "c0;c1;c2;"));
    }

    #[tokio::test]
    async fn stalled_stream_ends_with_an_error() {
        let ring = KeyRing::generate("k1");
        let broker = keys_server(&ring).await;
        let up = slow_upstream(2, Duration::from_secs(1), true).await;
        let h = harness_t(&broker.uri(), &up, true, true, Duration::from_secs(1)).await;
        let t = mint(&ring, AUD, Duration::from_secs(60));
        let r = post(&h, Some(&format!("Bearer {t}"))).await;
        assert_eq!(r.status(), 200);
        assert!(
            r.text().await.is_err(),
            "truncated stream must surface as an error"
        );
    }

    #[tokio::test]
    async fn key_refresh_is_throttled_under_garbage_load() {
        let ring = KeyRing::generate("k1");
        let broker = keys_server(&ring).await;
        let h = harness(&broker.uri(), DEAD, true, true).await;
        let foreign = KeyRing::generate("kx");
        let t = mint(&foreign, AUD, Duration::from_secs(60));
        let h = Arc::new(h);
        let mut js = vec![];
        for _ in 0..20 {
            let (h, t) = (h.clone(), t.clone());
            js.push(tokio::spawn(async move { status_with(&h, &t).await.0 }));
        }
        for j in js {
            assert_eq!(j.await.unwrap(), 401);
        }
        let fetches = broker.received_requests().await.unwrap().len();
        assert!(
            fetches <= 2,
            "initial load + at most one refresh, got {fetches}"
        );
    }

    #[tokio::test]
    async fn over_limit_body_unauthenticated_is_401_not_413() {
        let ring = KeyRing::generate("k1");
        let broker = keys_server(&ring).await;
        let h = harness(&broker.uri(), DEAD, true, true).await;
        let r = reqwest::Client::new()
            .post(format!("{}/mcp", h.base))
            .body(vec![b'a'; BODY_LIMIT + 1])
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 401);
    }

    #[tokio::test]
    async fn redirects_are_not_followed() {
        let ring = KeyRing::generate("k1");
        let broker = keys_server(&ring).await;
        let target = MockServer::start().await;
        Mock::given(wiremock::matchers::any())
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&target)
            .await;
        let up = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(302).insert_header("location", format!("{}/x", target.uri())),
            )
            .mount(&up)
            .await;
        let h = harness(&broker.uri(), &format!("{}/mcp", up.uri()), true, true).await;
        let t = mint(&ring, AUD, Duration::from_secs(60));
        let r = post(&h, Some(&format!("Bearer {t}"))).await;
        assert_eq!(r.status(), 302);
    }

    #[tokio::test]
    async fn over_limit_body_is_413_and_not_forwarded() {
        let ring = KeyRing::generate("k1");
        let broker = keys_server(&ring).await;
        let up = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&up)
            .await;
        let h = harness(&broker.uri(), &format!("{}/mcp", up.uri()), true, true).await;
        let t = mint(&ring, AUD, Duration::from_secs(60));
        let r = reqwest::Client::new()
            .post(format!("{}/mcp", h.base))
            .header("authorization", format!("Bearer {t}"))
            .body(vec![b'a'; BODY_LIMIT + 1])
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 413);
    }

    #[test]
    fn from_env_names_the_missing_variable() {
        let all = |k: &str| {
            Some(String::from(match k {
                "KUBECLAW_BROKER_URL" => "http://b/",
                "KUBECLAW_CAPABILITY_NAME" => "c",
                "UPSTREAM_TOKEN_FILE" => "/t",
                _ => return None,
            }))
        };
        let c = ProxyConfig::from_lookup(all).unwrap();
        assert_eq!(c.upstream_url, "http://127.0.0.1:9090/mcp");
        assert_eq!(c.bind, "0.0.0.0:8080");
        assert_eq!(c.timeout, Duration::from_secs(120));
        assert_eq!(c.broker_url, "http://b");
        for missing in [
            "KUBECLAW_BROKER_URL",
            "KUBECLAW_CAPABILITY_NAME",
            "UPSTREAM_TOKEN_FILE",
        ] {
            let e = ProxyConfig::from_lookup(|k| if k == missing { None } else { all(k) })
                .unwrap_err()
                .to_string();
            assert!(e.contains(missing), "{e}");
        }
        let e = ProxyConfig::from_lookup(|k| {
            if k == "PROXY_TIMEOUT_SECS" {
                Some("x".into())
            } else {
                all(k)
            }
        })
        .unwrap_err()
        .to_string();
        assert!(e.contains("PROXY_TIMEOUT_SECS"));
    }

    #[test]
    fn explicit_proxy_timeout_overrides_the_120s_default() {
        let lookup = |timeout: Option<&'static str>| {
            move |k: &str| {
                Some(String::from(match k {
                    "KUBECLAW_BROKER_URL" => "http://b/",
                    "KUBECLAW_CAPABILITY_NAME" => "c",
                    "UPSTREAM_TOKEN_FILE" => "/t",
                    "PROXY_TIMEOUT_SECS" => return timeout.map(String::from),
                    _ => return None,
                }))
            }
        };
        let unset = ProxyConfig::from_lookup(lookup(None)).unwrap();
        assert_eq!(unset.timeout, Duration::from_secs(120));
        let set = ProxyConfig::from_lookup(lookup(Some("45"))).unwrap();
        assert_eq!(set.timeout, Duration::from_secs(45));
    }
}

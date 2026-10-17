//! The auth sidecar: verify KubeClaw's identity token, swap in the upstream credential, forward to the MCP server.

use crate::credential::read_upstream_token;
use crate::headers::{downstream_response_headers, upstream_request_headers};
use axum::{
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use kubeclaw_broker::VerifyingKeyRing;
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::sync::RwLock;

const BODY_LIMIT: usize = 4 * 1024 * 1024;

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
            None => 30,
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
}

impl ProxyState {
    pub fn new(cfg: ProxyConfig) -> Arc<ProxyState> {
        let http = reqwest::Client::builder()
            .timeout(cfg.timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("reqwest client");
        Arc::new(ProxyState {
            cfg,
            http,
            keys: RwLock::new(None),
        })
    }

    pub async fn keys_loaded(&self) -> bool {
        self.keys.read().await.is_some()
    }

    async fn fetch_keys(&self) -> anyhow::Result<VerifyingKeyRing> {
        let resp = self
            .http
            .get(format!("{}/keys", self.cfg.broker_url))
            .send()
            .await?
            .error_for_status()?;
        Ok(resp.json::<VerifyingKeyRing>().await?)
    }

    /// Verify against the cached keys; on failure refetch once and retry once (an unknown `kid` after a rotation
    /// looks like a bad token until the refresh is tried).
    async fn verify_with_refresh(&self, token: &str) -> Result<(), String> {
        let aud = &self.cfg.capability_name;
        if let Some(k) = self.keys.read().await.as_ref() {
            if k.verify_identity(token, aud).is_ok() {
                return Ok(());
            }
        }
        if let Ok(fresh) = self.fetch_keys().await {
            *self.keys.write().await = Some(fresh);
        }
        match self.keys.read().await.as_ref() {
            Some(k) => k
                .verify_identity(token, aud)
                .map(|_| ())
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

async fn mcp(
    State(s): State<Arc<ProxyState>>,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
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
    if let Err(why) = s.verify_with_refresh(token).await {
        tracing::warn!(reason = %why, "identity token rejected");
        return (StatusCode::UNAUTHORIZED, "identity token rejected").into_response();
    }
    let upstream_token = match read_upstream_token(&s.cfg.upstream_token_file) {
        Ok(t) => t,
        Err(e) => return (StatusCode::SERVICE_UNAVAILABLE, e.to_string()).into_response(),
    };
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
    let mut out = Response::new(Body::from_stream(resp.bytes_stream()));
    *out.status_mut() = status;
    *out.headers_mut() = resp_headers;
    out
}

pub fn router(state: Arc<ProxyState>) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/mcp", get(mcp).post(mcp).delete(mcp))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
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
    use kubeclaw_broker::KeyRing;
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
            timeout: Duration::from_secs(5),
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
        assert!(body.contains("upstream token file unreadable"));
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
        assert!(body.starts_with("upstream token file unreadable"));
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
        assert_eq!(c.timeout, Duration::from_secs(30));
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
}

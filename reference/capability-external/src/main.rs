//! capability-external: a throwaway e2e VEHICLE (docs/specs/2026-10-07-v2-workload-identity.md SD13) for a capability that
//! runs in its OWN namespace and obtains its gateway credential by EXCHANGING its projected ServiceAccount token. It is
//! not a template for production capabilities (but its inbound verification and outbound token handling follow the
//! author guide, docs/capability-author-guide.md section 5b).
//!
//! Tools (each returns one line of text the e2e asserts on):
//!   exchange        POST the projected token to /kubeclaw-gateway/v1/service-token -> `exchange=<status> [<code>]`
//!   hold            exchange and remember the delegation -> `hold exchange=<status> [<code>]`
//!   use_held        POST /v1/messages with the held delegation -> `use_held llm=<status> [<code>]`
//!   llm_as_service  exchange, then /v1/messages -> `exchange=<status> llm=<status> [<code>]`
//!   direct_llm      TCP-connect to the mock LLM directly -> `direct_llm connected | could not connect`
//!   reset_cache     forget the cached service token (test control) -> `reset_cache ok`
//!
//! Inbound: every `/mcp` request must carry `Authorization: Bearer <identity token>`, verified exactly as the guide
//! says (EdDSA via the broker's `GET /keys`, `aud` = this capability's name, not expired, one key refresh on a failure);
//! anything else is a 401. That also proves the cross-namespace identity path.
//!
//! Outbound: the exchanged service token is cached until `expires_at - 60 s` and reused by `llm_as_service`. The
//! ServiceAccount token FILE is re-read on every exchange because kubelet rotates the projected file in place; a
//! process that read it once would present an expired token after the rotation.
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use kubeclaw_broker::VerifyingKeyRing;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::RwLock;

/// A cached service token is reused until this many seconds before its `expires_at`.
const REFRESH_MARGIN_SECS: i64 = 60;

struct Config {
    capability_name: String,
    broker_url: String,
    token_path: String,
    exchange_url: String,
    gateway_url: String,
    model: String,
    direct_llm_addr: String,
    bind: String,
}

impl Config {
    fn from_env() -> Self {
        let broker = std::env::var("KUBECLAW_BROKER_URL").expect("KUBECLAW_BROKER_URL must be set");
        Config {
            capability_name: std::env::var("KUBECLAW_CAPABILITY_NAME")
                .expect("KUBECLAW_CAPABILITY_NAME must be set"),
            broker_url: broker.clone(),
            token_path: std::env::var("KUBECLAW_SA_TOKEN_PATH")
                .unwrap_or_else(|_| "/var/run/secrets/kubeclaw/token".to_string()),
            exchange_url: format!("{broker}/kubeclaw-gateway/v1/service-token"),
            gateway_url: format!("{broker}/kubeclaw-gateway"),
            model: std::env::var("KUBECLAW_MODEL")
                .unwrap_or_else(|_| "claude-3-5-sonnet-fake".to_string()),
            direct_llm_addr: std::env::var("KUBECLAW_DIRECT_LLM_ADDR")
                .unwrap_or_else(|_| "fake-llm.kubeclaw-e2e.svc.cluster.local:8080".to_string()),
            bind: std::env::var("KUBECLAW_HTTP_BIND")
                .unwrap_or_else(|_| "0.0.0.0:8080".to_string()),
        }
    }
}

struct App {
    cfg: Config,
    http: reqwest::Client,
    held: Mutex<Option<String>>,
    /// `(service token, expires_at unix seconds)` from the last exchange.
    cache: Mutex<Option<(String, i64)>>,
    /// Refreshed once on a verification failure (the broker rotated), never on a schedule.
    keys: RwLock<VerifyingKeyRing>,
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// The cached token while it is more than `REFRESH_MARGIN_SECS` from expiry, else `None`.
fn usable(cache: &Option<(String, i64)>, now: i64) -> Option<String> {
    cache
        .as_ref()
        .filter(|(_, exp)| now < exp - REFRESH_MARGIN_SECS)
        .map(|(t, _)| t.clone())
}

fn bearer_token(headers: &HeaderMap) -> Option<String> {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::to_string)
}

async fn fetch_keys(http: &reqwest::Client, broker_url: &str) -> anyhow::Result<VerifyingKeyRing> {
    let resp = http
        .get(format!("{broker_url}/keys"))
        .send()
        .await?
        .error_for_status()?;
    Ok(resp.json::<VerifyingKeyRing>().await?)
}

/// Verifies against the cached key set; on failure refreshes the set once and retries once (an unknown `kid` after a
/// broker rotation looks the same as a bad token until the refresh is tried).
async fn verify_with_refresh(app: &App, token: &str) -> Result<(), String> {
    if app
        .keys
        .read()
        .await
        .verify_identity(token, &app.cfg.capability_name)
        .is_ok()
    {
        return Ok(());
    }
    if let Ok(fresh) = fetch_keys(&app.http, &app.cfg.broker_url).await {
        *app.keys.write().await = fresh;
    }
    app.keys
        .read()
        .await
        .verify_identity(token, &app.cfg.capability_name)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// The code of a gateway error body (`error.message` up to the first `:`), or `unparsable`.
fn error_code(body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| {
            v["error"]["message"]
                .as_str()
                .map(|m| m.split(':').next().unwrap_or("").to_string())
        })
        .filter(|c| !c.is_empty())
        .unwrap_or_else(|| "unparsable".to_string())
}

/// `Ok((delegation, expires_at))` for a 200 with a token and an expiry, else `Err("<status> <code>")`.
fn exchange_outcome(status: u16, body: &str) -> Result<(String, i64), String> {
    if status == 200 {
        let v = serde_json::from_str::<Value>(body).unwrap_or(Value::Null);
        return match (v["token"].as_str(), v["expires_at"].as_i64()) {
            (Some(t), Some(exp)) => Ok((t.to_string(), exp)),
            (None, _) => Err("200 no_token".to_string()),
            (Some(_), None) => Err("200 no_expiry".to_string()),
        };
    }
    Err(format!("{status} {}", error_code(body)))
}

/// `<status>` for a 2xx, `<status> <code>` otherwise.
fn status_line(status: u16, body: &str) -> String {
    if (200..300).contains(&status) {
        status.to_string()
    } else {
        format!("{status} {}", error_code(body))
    }
}

fn read_token(path: &str) -> Result<String, String> {
    std::fs::read_to_string(path)
        .map(|t| t.trim().to_string())
        .map_err(|e| format!("cannot read the projected token at {path}: {e}"))
}

fn tools_list() -> Value {
    let tool = |name: &str, description: &str| json!({"name": name, "description": description, "inputSchema": {"type": "object", "properties": {}}});
    json!({"tools": [
        tool("exchange", "Exchange the projected ServiceAccount token for a gateway delegation"),
        tool("hold", "Exchange and remember the delegation"),
        tool("use_held", "Call the gateway LLM with the held delegation"),
        tool("llm_as_service", "Exchange, then call the gateway LLM"),
        tool("direct_llm", "Try to reach the mock LLM directly (must fail under the reference policy)"),
        tool("reset_cache", "TEST CONTROL, not part of the capability contract: forget the cached service token"),
    ]})
}

fn text_result(text: String) -> Value {
    json!({"content": [{"type": "text", "text": text}], "isError": false})
}

/// A real exchange, every time (the SA token file is re-read: kubelet rotates it in place).
async fn exchange(app: &App) -> Result<(String, i64), String> {
    let sa = read_token(&app.cfg.token_path)?;
    let resp = app
        .http
        .post(&app.cfg.exchange_url)
        .json(&json!({"token": sa}))
        .send()
        .await
        .map_err(|e| format!("exchange unreachable: {e}"))?;
    let status = resp.status().as_u16();
    let body = resp.text().await.unwrap_or_default();
    exchange_outcome(status, &body)
}

async fn call_llm(app: &App, delegation: &str) -> Result<String, String> {
    let resp = app
        .http
        .post(format!("{}/v1/messages", app.cfg.gateway_url))
        .header("x-kubeclaw-delegation", delegation)
        .json(&json!({"model": app.cfg.model, "max_tokens": 16,
                      "messages": [{"role": "user", "content": "hello from an external capability"}]}))
        .send()
        .await
        .map_err(|e| format!("gateway unreachable: {e}"))?;
    let status = resp.status().as_u16();
    let body = resp.text().await.unwrap_or_default();
    Ok(status_line(status, &body))
}

/// The cached service token, else a real exchange (which fills the cache). `true` when it came from the cache.
async fn service_token(app: &App) -> Result<(String, bool), String> {
    let cached = usable(&app.cache.lock().unwrap(), now_secs());
    if let Some(t) = cached {
        return Ok((t, true));
    }
    let (t, exp) = exchange(app).await?;
    *app.cache.lock().unwrap() = Some((t.clone(), exp));
    Ok((t, false))
}

async fn run_tool(app: &App, tool: &str) -> Result<String, String> {
    match tool {
        // `exchange` and `hold` always do a REAL exchange (the e2e asserts what the coordinator says now, not a cache).
        "exchange" => Ok(match exchange(app).await {
            Ok((t, exp)) => {
                *app.cache.lock().unwrap() = Some((t, exp));
                "exchange=200".to_string()
            }
            Err(e) => format!("exchange={e}"),
        }),
        "hold" => Ok(match exchange(app).await {
            Ok((t, exp)) => {
                *app.cache.lock().unwrap() = Some((t.clone(), exp));
                *app.held.lock().unwrap() = Some(t);
                "hold exchange=200".to_string()
            }
            Err(e) => format!("hold exchange={e}"),
        }),
        "use_held" => {
            let held = app.held.lock().unwrap().clone();
            let Some(held) = held else {
                return Ok("use_held no held token".to_string());
            };
            Ok(format!("use_held llm={}", call_llm(app, &held).await?))
        }
        "llm_as_service" => {
            let (token, cached) = match service_token(app).await {
                Ok(x) => x,
                Err(e) => return Ok(format!("exchange={e}")),
            };
            let mut llm = call_llm(app, &token).await?;
            // A cached token the coordinator revoked (rotate) or disabled: drop it and exchange once more.
            if cached && (llm.starts_with("401") || llm.starts_with("403")) {
                *app.cache.lock().unwrap() = None;
                match service_token(app).await {
                    Ok((t, _)) => llm = call_llm(app, &t).await?,
                    Err(e) => return Ok(format!("exchange={e}")),
                }
            }
            Ok(format!("exchange=200 llm={llm}"))
        }
        "reset_cache" => {
            *app.cache.lock().unwrap() = None;
            Ok("reset_cache ok".to_string())
        }
        "direct_llm" => {
            let connect = tokio::net::TcpStream::connect(app.cfg.direct_llm_addr.clone());
            Ok(
                match tokio::time::timeout(Duration::from_secs(3), connect).await {
                    Ok(Ok(_)) => "direct_llm connected".to_string(),
                    _ => "direct_llm could not connect".to_string(),
                },
            )
        }
        other => Err(format!("unknown tool: {other}")),
    }
}

async fn mcp(State(app): State<Arc<App>>, headers: HeaderMap, Json(req): Json<Value>) -> Response {
    let Some(token) = bearer_token(&headers) else {
        return (
            StatusCode::UNAUTHORIZED,
            "missing Authorization: Bearer identity token",
        )
            .into_response();
    };
    if let Err(e) = verify_with_refresh(&app, &token).await {
        tracing::warn!(error = %e, "identity token rejected");
        return (StatusCode::UNAUTHORIZED, "identity token rejected").into_response();
    }
    let id = req.get("id").cloned().unwrap_or(Value::Null);
    let result = match req.get("method").and_then(Value::as_str).unwrap_or("") {
        "initialize" => Ok(json!({"protocolVersion": "2025-06-18", "capabilities": {},
                                  "serverInfo": {"name": "capability-external", "version": env!("CARGO_PKG_VERSION")}})),
        "tools/list" => Ok(tools_list()),
        "tools/call" => {
            let name = req["params"]["name"].as_str().unwrap_or("").to_string();
            run_tool(&app, &name).await.map(text_result)
        }
        other => Err(format!("unknown method: {other}")),
    };
    Json(match result {
        Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
        Err(m) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32000, "message": m}}),
    })
    .into_response()
}

#[tokio::main]
async fn main() {
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate()).expect("install SIGTERM handler");
        tokio::spawn(async move {
            term.recv().await;
            std::process::exit(0);
        });
    }
    tracing_subscriber::fmt::init();
    let cfg = Config::from_env();
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .expect("reqwest client");
    let bind = cfg.bind.clone();
    // Nothing to serve without a key set: retry until the broker answers, then bind (readiness means "can verify").
    let keys = loop {
        match fetch_keys(&http, &cfg.broker_url).await {
            Ok(k) => break k,
            Err(e) => {
                tracing::warn!(error = %e, "fetching verifying keys failed; retrying");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    };
    let app = Arc::new(App {
        cfg,
        http,
        held: Mutex::new(None),
        cache: Mutex::new(None),
        keys: RwLock::new(keys),
    });
    let router = Router::new()
        .route("/mcp", post(mcp))
        .route("/healthz", get(|| async { "ok" }))
        .with_state(app);
    let listener = tokio::net::TcpListener::bind(&bind)
        .await
        .expect("binding KUBECLAW_HTTP_BIND");
    tracing::info!(bind = %bind, "capability-external listening");
    axum::serve(listener, router).await.expect("axum::serve");
}

#[cfg(test)]
mod tests {
    use super::*;
    use kubeclaw_broker::KeyRing;

    #[test]
    fn error_code_reads_the_gateway_message_prefix() {
        let body = r#"{"type":"error","error":{"type":"authentication_error","message":"invalid_workload_token: the workload token was not accepted"}}"#;
        assert_eq!(error_code(body), "invalid_workload_token");
        for junk in [
            "",
            "nope",
            "{}",
            r#"{"error":{"message":""}}"#,
            r#"{"error":{"message":5}}"#,
        ] {
            assert_eq!(error_code(junk), "unparsable", "{junk:?}");
        }
    }

    #[test]
    fn exchange_outcome_distinguishes_a_token_from_every_refusal() {
        assert_eq!(
            exchange_outcome(200, r#"{"token":"T","expires_in":900,"expires_at":1}"#),
            Ok(("T".to_string(), 1))
        );
        assert_eq!(exchange_outcome(200, "{}"), Err("200 no_token".to_string()));
        assert_eq!(
            exchange_outcome(200, r#"{"token":"T"}"#),
            Err("200 no_expiry".to_string())
        );
        let refused = r#"{"error":{"message":"principal_disabled: the principal behind this token is disabled"}}"#;
        assert_eq!(
            exchange_outcome(403, refused),
            Err("403 principal_disabled".to_string())
        );
        assert_eq!(
            exchange_outcome(503, "boom"),
            Err("503 unparsable".to_string())
        );
    }

    #[test]
    fn status_line_names_the_code_only_for_a_failure() {
        assert_eq!(status_line(200, "{}"), "200");
        assert_eq!(
            status_line(401, r#"{"error":{"message":"token_revoked: x"}}"#),
            "401 token_revoked"
        );
    }

    #[test]
    fn read_token_trims_the_file_and_names_the_path_on_error() {
        let dir = std::env::temp_dir().join(format!("cap-ext-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("token");
        std::fs::write(&p, "abc.def.ghi\n").unwrap();
        assert_eq!(read_token(p.to_str().unwrap()).unwrap(), "abc.def.ghi");
        let err = read_token(dir.join("missing").to_str().unwrap()).unwrap_err();
        assert!(err.contains("missing"), "{err}");
    }

    #[test]
    fn the_tool_list_names_the_tools_the_e2e_calls() {
        let names: Vec<String> = tools_list()["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            names,
            [
                "exchange",
                "hold",
                "use_held",
                "llm_as_service",
                "direct_llm",
                "reset_cache"
            ]
        );
    }

    fn app_with(cfg: Config, keys: VerifyingKeyRing) -> App {
        App {
            cfg,
            http: reqwest::Client::new(),
            held: Mutex::new(None),
            cache: Mutex::new(None),
            keys: RwLock::new(keys),
        }
    }

    fn cfg_for(base: &str, token_path: &str) -> Config {
        Config {
            capability_name: "external".into(),
            broker_url: base.into(),
            token_path: token_path.into(),
            exchange_url: format!("{base}/kubeclaw-gateway/v1/service-token"),
            gateway_url: format!("{base}/kubeclaw-gateway"),
            model: "m".into(),
            direct_llm_addr: "127.0.0.1:1".into(),
            bind: "127.0.0.1:0".into(),
        }
    }

    #[tokio::test]
    async fn an_unknown_tool_is_an_error_not_a_silent_ok() {
        let app = app_with(
            cfg_for("http://127.0.0.1:1", "/nonexistent"),
            KeyRing::generate("k0").verifying_only(),
        );
        assert!(run_tool(&app, "nope").await.is_err());
        // Positive controls: direct_llm to a closed port reports the failure text; use_held with nothing held says so.
        assert_eq!(
            run_tool(&app, "direct_llm").await.unwrap(),
            "direct_llm could not connect"
        );
        assert_eq!(
            run_tool(&app, "use_held").await.unwrap(),
            "use_held no held token"
        );
        assert!(run_tool(&app, "exchange")
            .await
            .unwrap()
            .starts_with("exchange=cannot read the projected token"));
    }

    #[test]
    fn a_cached_token_is_usable_until_sixty_seconds_before_expiry() {
        let c = Some(("T".to_string(), 1000));
        assert_eq!(usable(&c, 939), Some("T".to_string()));
        assert_eq!(
            usable(&c, 940),
            None,
            "exactly at the margin: exchange again"
        );
        assert_eq!(usable(&c, 2000), None);
        assert_eq!(usable(&None, 0), None);
    }

    #[tokio::test]
    async fn identity_verification_accepts_only_this_capabilitys_unexpired_broker_signed_token() {
        let ring = KeyRing::generate("k1");
        let app = app_with(cfg_for("http://127.0.0.1:1", "/x"), ring.verifying_only());
        let good = ring
            .mint_identity("p", "c", "r", "external", Duration::from_secs(60))
            .unwrap();
        assert_eq!(verify_with_refresh(&app, &good).await, Ok(()));
        let other_aud = ring
            .mint_identity("p", "c", "r", "someone-else", Duration::from_secs(60))
            .unwrap();
        assert!(
            verify_with_refresh(&app, &other_aud).await.is_err(),
            "wrong audience"
        );
        let foreign = KeyRing::generate("k1")
            .mint_identity("p", "c", "r", "external", Duration::from_secs(60))
            .unwrap();
        assert!(
            verify_with_refresh(&app, &foreign).await.is_err(),
            "signed by another key under the same kid"
        );
        assert!(verify_with_refresh(&app, "not.a.jwt").await.is_err());
        assert!(verify_with_refresh(&app, "").await.is_err());
    }

    #[tokio::test]
    async fn stale_cached_keys_are_refreshed_once_from_the_broker_on_an_unknown_kid() {
        let mut ring = KeyRing::generate("k1");
        ring.rotate("k2");
        let token = ring
            .mint_identity("p", "c", "r", "external", Duration::from_secs(60))
            .unwrap();
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/keys"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(ring.verifying_only()))
            .expect(1)
            .mount(&server)
            .await;
        let app = app_with(
            cfg_for(&server.uri(), "/x"),
            KeyRing::generate("k0").verifying_only(),
        );
        assert_eq!(verify_with_refresh(&app, &token).await, Ok(()));
    }

    #[tokio::test]
    async fn llm_as_service_exchanges_once_then_reuses_the_cached_token_and_re_exchanges_after_a_revocation(
    ) {
        let dir = std::env::temp_dir().join(format!("cap-ext-cache-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let tok = dir.join("token");
        std::fs::write(&tok, "sa.jwt\n").unwrap();
        let server = wiremock::MockServer::start().await;
        let far = now_secs() + 900;
        let exchange = wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/kubeclaw-gateway/v1/service-token",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(json!({"token": "T", "expires_in": 900, "expires_at": far})),
            )
            .mount_as_scoped(&server)
            .await;
        let llm_ok = wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/kubeclaw-gateway/v1/messages"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({})))
            .mount_as_scoped(&server)
            .await;
        let app = app_with(
            cfg_for(&server.uri(), tok.to_str().unwrap()),
            KeyRing::generate("k").verifying_only(),
        );
        for _ in 0..3 {
            assert_eq!(
                run_tool(&app, "llm_as_service").await.unwrap(),
                "exchange=200 llm=200"
            );
        }
        let exchanges = |r: &[wiremock::Request]| {
            r.iter()
                .filter(|q| q.url.path().ends_with("service-token"))
                .count()
        };
        assert_eq!(
            exchanges(&server.received_requests().await.unwrap()),
            1,
            "one exchange for three calls"
        );
        // The explicit control forgets the cache: the next call exchanges again.
        assert_eq!(
            run_tool(&app, "reset_cache").await.unwrap(),
            "reset_cache ok"
        );
        run_tool(&app, "llm_as_service").await.unwrap();
        assert_eq!(exchanges(&server.received_requests().await.unwrap()), 2);
        // A revoked cached token (401): dropped, exchanged anew, retried once.
        drop(llm_ok);
        let revoked = wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/kubeclaw-gateway/v1/messages"))
            .respond_with(
                wiremock::ResponseTemplate::new(401)
                    .set_body_json(json!({"error": {"message": "token_revoked: x"}})),
            )
            .mount_as_scoped(&server)
            .await;
        assert_eq!(
            run_tool(&app, "llm_as_service").await.unwrap(),
            "exchange=200 llm=401 token_revoked",
            "after the retry the revoked answer is reported"
        );
        assert_eq!(
            exchanges(&server.received_requests().await.unwrap()),
            3,
            "re-exchanged once after the 401"
        );
        drop((exchange, revoked));
    }
}

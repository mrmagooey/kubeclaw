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
//!   third_party     exchange, then GET the `echo-credentialed` route with the broker token -> `third_party status=<n> body=...`
//!   third_party_denied  the same broker token against the declared-but-ungranted `chat` route (never retried)
//!   hold_broker     exchange and remember the broker token -> `hold_broker exchange=200 broker=yes|no`
//!   use_held_broker replay the held broker token against `echo-credentialed` -> `use_held_broker status=<n> body=...`
//!   user_service    GET the per-user service URL from _meta["kubeclaw/user_services"] with the x-kubeclaw-user-credentials token -> `user_service status=<n> body=...` or `user_service no_user_credentials`
//!
//! Inbound: every `/mcp` request must carry `Authorization: Bearer <identity token>`, verified exactly as the guide
//! says (EdDSA via the broker's `GET /keys`, `aud` = this capability's name, not expired, a key refresh only on an unknown `kid`, rate-limited);
//! anything else is a 401. That also proves the cross-namespace identity path.
//!
//! Outbound: the exchanged service token is cached until `expires_at - 60 s` and reused by `llm_as_service`. The
//! ServiceAccount token FILE is re-read on every exchange because kubelet rotates the projected file in place; a
//! process that read it once would present an expired token after the rotation.
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use kubeclaw_capability_sdk::{bearer_token as sdk_bearer_token, KeyClient};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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

/// What one exchange returned: the delegation and, iff the operator granted any declared credential (G6b), the broker
/// token with its expiry.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Exchanged {
    delegation: String,
    expires_at: i64,
    broker: Option<(String, i64)>,
}

struct App {
    cfg: Config,
    http: reqwest::Client,
    /// For the per-user broker call: never follows a redirect (the token must not leave the origin named in `_meta`).
    no_redirect: reqwest::Client,
    held: Mutex<Option<String>>,
    held_broker: Mutex<Option<String>>,
    /// The last exchange (delegation, and the broker token iff the operator granted a declared credential).
    cache: Mutex<Option<Exchanged>>,
    /// Refreshed only when a token names an unknown `kid` (the broker rotated): single-flight, rate-limited, body-capped.
    keys: KeyClient,
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// The cached exchange while it is more than `REFRESH_MARGIN_SECS` from the EARLIER of its two expiries, else `None`.
fn usable(cache: &Option<Exchanged>, now: i64) -> Option<Exchanged> {
    cache
        .as_ref()
        .filter(|e| {
            let soonest = e
                .broker
                .as_ref()
                .map_or(e.expires_at, |(_, b)| e.expires_at.min(*b));
            now < soonest - REFRESH_MARGIN_SECS
        })
        .cloned()
}

fn bearer_token(headers: &HeaderMap) -> Option<String> {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(sdk_bearer_token)
        .map(str::to_string)
}

/// The slash spelling of a reserved hook name (`kubeclaw.on_x` -> `kubeclaw/on_x`); anything else unchanged. Both spellings of an
/// unknown tool reach the same "unknown tool" answer, and only after a strict verify.
fn canonical_name(name: &str) -> std::borrow::Cow<'_, str> {
    match name.strip_prefix("kubeclaw.") {
        Some(rest) => std::borrow::Cow::Owned(format!("kubeclaw/{rest}")),
        None => std::borrow::Cow::Borrowed(name),
    }
}

/// Which verifier a request needs. Chosen from the parsed body only, never from the token (fail-closed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Choice {
    /// A token of any purpose: only for requests that run no tool (`initialize`, `tools/list`, `notifications/*`).
    AnyPurpose,
    /// A token with NO purpose (a probe, lifecycle or task_event token is refused). This vehicle serves no hooks, so every
    /// `tools/call` is strict.
    Strict,
}

/// Fail-closed choice of verifier, plus the canonical tool name on `tools/call` (the ONE canonicalisation). Any-purpose ONLY for a
/// JSON object whose `method` is exactly `initialize`, exactly `tools/list` or starts with `notifications/`. Everything else is
/// `Strict`: a batch (array) body, an absent, non-string or unknown `method`, and a `tools/call` with an absent or non-string
/// `params.name`.
fn verifier_for(body: &Value) -> (Choice, Option<String>) {
    let Some(method) = body
        .as_object()
        .and_then(|o| o.get("method"))
        .and_then(Value::as_str)
    else {
        return (Choice::Strict, None);
    };
    match method {
        "initialize" | "tools/list" => (Choice::AnyPurpose, None),
        m if m.starts_with("notifications/") => (Choice::AnyPurpose, None),
        "tools/call" => match body["params"]["name"].as_str() {
            Some(n) => (Choice::Strict, Some(canonical_name(n).into_owned())),
            None => (Choice::Strict, None),
        },
        _ => (Choice::Strict, None),
    }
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

/// `Ok(Exchanged)` for a 200 with a token and an expiry, else `Err("<status> <code>")`.
fn exchange_outcome(status: u16, body: &str) -> Result<Exchanged, String> {
    if status == 200 {
        let v = serde_json::from_str::<Value>(body).unwrap_or(Value::Null);
        let broker = match (v["broker_token"].as_str(), v["broker_expires_at"].as_i64()) {
            (Some(t), Some(exp)) => Some((t.to_string(), exp)),
            (None, _) => None,
            (Some(_), None) => return Err("200 no_broker_expiry".to_string()),
        };
        return match (v["token"].as_str(), v["expires_at"].as_i64()) {
            (Some(t), Some(exp)) => Ok(Exchanged {
                delegation: t.to_string(),
                expires_at: exp,
                broker,
            }),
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
        tool("third_party", "Exchange, then GET the echo-credentialed route with the broker token"),
        tool("third_party_denied", "Exchange, then GET the declared-but-ungranted chat route with the broker token (expect 403)"),
        tool("hold_broker", "Exchange and remember the broker token"),
        tool("use_held_broker", "GET the echo-credentialed route with the held broker token"),
        json!({"name": "user_service", "description": "GET the caller's per-user upstream through the broker with the per-call user-credential token",
               "inputSchema": {"type": "object", "properties": {"service": {"type": "string"}}}}),
    ]})
}

fn text_result(text: String) -> Value {
    json!({"content": [{"type": "text", "text": text}], "isError": false})
}

/// A real exchange, every time (the SA token file is re-read: kubelet rotates it in place).
async fn exchange(app: &App) -> Result<Exchanged, String> {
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

/// A real exchange whose result also fills the cache (every tool that exchanges for its own sake does this).
async fn exchange_and_cache(app: &App) -> Result<Exchanged, String> {
    let e = exchange(app).await?;
    *app.cache.lock().unwrap() = Some(e.clone());
    Ok(e)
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

/// The cached exchange, else a real one (which fills the cache). `true` when it came from the cache. With
/// `need_broker`, an exchange without a broker token is NOT served from the cache: the operator may have granted the
/// credential since, and an exchange is cheap (author guide: exchange again whenever you lack what you need).
async fn service_exchange(app: &App, need_broker: bool) -> Result<(Exchanged, bool), String> {
    let cached = usable(&app.cache.lock().unwrap(), now_secs());
    if let Some(e) = cached.filter(|e| !need_broker || e.broker.is_some()) {
        return Ok((e, true));
    }
    let e = exchange(app).await?;
    *app.cache.lock().unwrap() = Some(e.clone());
    Ok((e, false))
}

const THIRD_PARTY_PATH: &str = "echo-credentialed/headers";
const DENIED_PATH: &str = "chat/v1/messages";

/// `GET <broker>/<path>` with the broker token in `x-kubeclaw-token`; the status and a one-line body snippet.
async fn broker_get(app: &App, path: &str, token: &str) -> Result<(u16, String), String> {
    let resp = app
        .http
        .get(format!("{}/{path}", app.cfg.broker_url))
        .header("x-kubeclaw-token", token)
        .send()
        .await
        .map_err(|e| format!("broker unreachable: {e}"))?;
    let status = resp.status().as_u16();
    let body = resp.text().await.unwrap_or_default();
    let line = body.split_whitespace().collect::<Vec<_>>().join(" ");
    Ok((status, line.chars().take(2000).collect()))
}

async fn run_tool(app: &App, tool: &str) -> Result<String, String> {
    match tool {
        // `exchange` and `hold` always do a REAL exchange (the e2e asserts what the coordinator says now, not a cache).
        "exchange" => Ok(match exchange_and_cache(app).await {
            Ok(_) => "exchange=200".to_string(),
            Err(e) => format!("exchange={e}"),
        }),
        "hold" => Ok(match exchange_and_cache(app).await {
            Ok(e) => {
                *app.held.lock().unwrap() = Some(e.delegation);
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
            let (e, cached) = match service_exchange(app, false).await {
                Ok(x) => x,
                Err(e) => return Ok(format!("exchange={e}")),
            };
            let mut llm = call_llm(app, &e.delegation).await?;
            // A cached token the coordinator revoked (rotate) or disabled: drop it and exchange once more.
            if cached && (llm.starts_with("401") || llm.starts_with("403")) {
                *app.cache.lock().unwrap() = None;
                match service_exchange(app, false).await {
                    Ok((e, _)) => llm = call_llm(app, &e.delegation).await?,
                    Err(e) => return Ok(format!("exchange={e}")),
                }
            }
            Ok(format!("exchange=200 llm={llm}"))
        }
        "reset_cache" => {
            *app.cache.lock().unwrap() = None;
            Ok("reset_cache ok".to_string())
        }
        "third_party" => {
            let (e, cached) = match service_exchange(app, true).await {
                Ok(x) => x,
                Err(e) => return Ok(format!("third_party exchange={e}")),
            };
            let Some((token, _)) = e.broker else {
                return Ok("third_party no_broker_token".to_string());
            };
            let (mut status, mut body) = broker_get(app, THIRD_PARTY_PATH, &token).await?;
            // A cached token the broker refuses (its exp, a removed grant, a rotated key): exchange once more.
            if cached && (status == 401 || status == 403) {
                *app.cache.lock().unwrap() = None;
                let fresh = match service_exchange(app, true).await {
                    Ok((e, _)) => e,
                    Err(e) => return Ok(format!("third_party exchange={e}")),
                };
                let Some((token, _)) = fresh.broker else {
                    return Ok("third_party no_broker_token".to_string());
                };
                (status, body) = broker_get(app, THIRD_PARTY_PATH, &token).await?;
            }
            Ok(format!("third_party status={status} body={body}"))
        }
        // The declared-but-never-granted route: the 403 IS the expected answer, so it is never retried.
        "third_party_denied" => {
            let (e, _) = match service_exchange(app, true).await {
                Ok(x) => x,
                Err(e) => return Ok(format!("third_party_denied exchange={e}")),
            };
            let Some((token, _)) = e.broker else {
                return Ok("third_party_denied no_broker_token".to_string());
            };
            let (status, body) = broker_get(app, DENIED_PATH, &token).await?;
            Ok(format!("third_party_denied status={status} body={body}"))
        }
        "hold_broker" => Ok(match exchange_and_cache(app).await {
            Ok(e) => {
                let has = e.broker.is_some();
                *app.held_broker.lock().unwrap() = e.broker.map(|(t, _)| t);
                format!(
                    "hold_broker exchange=200 broker={}",
                    if has { "yes" } else { "no" }
                )
            }
            Err(e) => format!("hold_broker exchange={e}"),
        }),
        "use_held_broker" => {
            let held = app.held_broker.lock().unwrap().clone();
            let Some(held) = held else {
                return Ok("use_held_broker no held broker token".to_string());
            };
            let (status, body) = broker_get(app, THIRD_PARTY_PATH, &held).await?;
            Ok(format!("use_held_broker status={status} body={body}"))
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

fn router(app: Arc<App>) -> Router {
    Router::new()
        .route("/mcp", post(mcp))
        .route("/healthz", get(|| async { "ok" }))
        .with_state(app)
}

const USER_CREDENTIALS_HEADER: &str = "x-kubeclaw-user-credentials";
const META_USER_SERVICES: &str = "kubeclaw/user_services";

/// `(name, url)` from `_meta["kubeclaw/user_services"]`: the entry named `wanted`, else the only entry. Never guesses among several.
fn user_service_target(meta: &Value, wanted: Option<&str>) -> Option<(String, String)> {
    let map = meta.get(META_USER_SERVICES)?.as_object()?;
    let entry = |(k, v): (&String, &Value)| v.as_str().map(|u| (k.clone(), u.to_string()));
    match wanted {
        Some(w) => map.get_key_value(w).and_then(entry),
        None if map.len() == 1 => map.iter().next().and_then(entry),
        None => None,
    }
}

/// The token is used for THIS call only: never cached, never logged, never forwarded anywhere but the broker URL named in `_meta`.
async fn user_service(app: &App, token: Option<&str>, params: &Value) -> String {
    let wanted = params["arguments"]["service"].as_str();
    let (Some(token), Some((_, url))) = (token, user_service_target(&params["_meta"], wanted))
    else {
        return "user_service no_user_credentials".to_string();
    };
    match app
        .no_redirect
        .get(format!("{url}/headers"))
        .header("x-kubeclaw-token", token)
        .send()
        .await
    {
        Err(e) => format!("user_service unreachable: {}", e.without_url()),
        Ok(resp) => {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            let line = body.split_whitespace().collect::<Vec<_>>().join(" ");
            format!(
                "user_service status={status} body={}",
                line.chars().take(2000).collect::<String>()
            )
        }
    }
}

async fn mcp(State(app): State<Arc<App>>, headers: HeaderMap, body: Bytes) -> Response {
    // The order: bearer, parse the body, choose, verify, dispatch. The body is taken as bytes so that a missing token is a 401
    // even when the body is malformed (the `Json` extractor would answer 400 first).
    let Some(token) = bearer_token(&headers) else {
        return (
            StatusCode::UNAUTHORIZED,
            "missing Authorization: Bearer identity token",
        )
            .into_response();
    };
    let parsed = serde_json::from_slice::<Value>(&body);
    let (choice, canonical) = match &parsed {
        Ok(req) => verifier_for(req),
        Err(_) => (Choice::Strict, None),
    };
    let verified = match choice {
        Choice::AnyPurpose => {
            app.keys
                .verify_any_purpose_with_refresh(&token, &app.cfg.capability_name)
                .await
        }
        Choice::Strict => {
            app.keys
                .verify_with_refresh(&token, &app.cfg.capability_name)
                .await
        }
    };
    if let Err(e) = verified {
        tracing::warn!(error = %e, "identity token rejected");
        return (StatusCode::UNAUTHORIZED, "identity token rejected").into_response();
    }
    let req = match parsed {
        Ok(req) => req,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                format!("Failed to parse the request body as JSON: {e}"),
            )
                .into_response()
        }
    };
    let user_token = headers
        .get(USER_CREDENTIALS_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let id = req.get("id").cloned().unwrap_or(Value::Null);
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    // A notification has no JSON-RPC response: 202 with an empty body (docs/capability-server-guide.md).
    if method.starts_with("notifications/") {
        return StatusCode::ACCEPTED.into_response();
    }
    let result = match method {
        "initialize" => Ok(json!({"protocolVersion": "2025-06-18", "capabilities": {},
                                  "serverInfo": {"name": "capability-external", "version": env!("CARGO_PKG_VERSION")}})),
        "tools/list" => Ok(tools_list()),
        "tools/call" => {
            let name = canonical.unwrap_or_default();
            if name == "user_service" {
                let out = user_service(&app, user_token.as_deref(), &req["params"]).await;
                Ok(text_result(out))
            } else {
                run_tool(&app, &name).await.map(text_result)
            }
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
    let no_redirect = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("reqwest client");
    let bind = cfg.bind.clone();
    // Nothing to serve without a key set: `connect` retries until the broker answers, then bind (readiness means "can verify").
    let keys = KeyClient::connect(http.clone(), cfg.broker_url.clone()).await;
    let app = Arc::new(App {
        cfg,
        http,
        no_redirect,
        held: Mutex::new(None),
        held_broker: Mutex::new(None),
        cache: Mutex::new(None),
        keys,
    });
    let router = router(app);
    let listener = tokio::net::TcpListener::bind(&bind)
        .await
        .expect("binding KUBECLAW_HTTP_BIND");
    tracing::info!(bind = %bind, "capability-external listening");
    axum::serve(listener, router).await.expect("axum::serve");
}

#[cfg(test)]
mod tests {
    use super::*;
    use kubeclaw_capability_sdk::{KeyRing, VerifyingKeyRing};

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

    fn app_with(cfg: Config, keys: VerifyingKeyRing) -> App {
        let client = KeyClient::from_ring(keys, cfg.broker_url.clone());
        app_with_client(cfg, client)
    }

    fn app_with_client(cfg: Config, keys: KeyClient) -> App {
        App {
            cfg,
            http: reqwest::Client::new(),
            no_redirect: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
            held: Mutex::new(None),
            held_broker: Mutex::new(None),
            cache: Mutex::new(None),
            keys,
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
    async fn notifications_get_202_with_an_empty_body_and_delete_is_405() {
        let ring = KeyRing::generate("k1");
        let app = Arc::new(app_with(
            cfg_for("http://127.0.0.1:1", "/x"),
            ring.verifying_only(),
        ));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let router = router(app);
        tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
        let ident = ring
            .mint_identity("p", "c", "r", "external", Duration::from_secs(60))
            .unwrap();
        let post = |body: Value, auth: bool| {
            let mut r = reqwest::Client::new()
                .post(format!("http://{addr}/mcp"))
                .json(&body);
            if auth {
                r = r.bearer_auth(&ident);
            }
            async move {
                let r = r.send().await.unwrap();
                (r.status().as_u16(), r.text().await.unwrap())
            }
        };
        let note = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        assert_eq!(post(note.clone(), true).await, (202, String::new()));
        // Positive controls: a request still gets a JSON-RPC answer; an unauthenticated notification is refused.
        let (status, body) = post(
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
            true,
        )
        .await;
        assert_eq!(status, 200);
        assert!(body.contains("tools"), "{body}");
        assert_eq!(post(note, false).await.0, 401);
        // The session DELETE has no route: 405.
        let del = reqwest::Client::new()
            .delete(format!("http://{addr}/mcp"))
            .send()
            .await
            .unwrap();
        assert_eq!(del.status().as_u16(), 405);
    }

    #[tokio::test]
    async fn no_token_and_a_malformed_json_body_is_401_before_any_parse_error() {
        let ring = KeyRing::generate("k1");
        let app = Arc::new(app_with(
            cfg_for("http://127.0.0.1:1", "/x"),
            ring.verifying_only(),
        ));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let router = router(app);
        tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
        let post = |auth: Option<String>, body: &'static str| async move {
            let mut r = reqwest::Client::new()
                .post(format!("http://{addr}/mcp"))
                .header("content-type", "application/json")
                .body(body);
            if let Some(t) = auth {
                r = r.bearer_auth(t);
            }
            r.send().await.unwrap().status().as_u16()
        };
        assert_eq!(post(None, "{not json").await, 401);
        assert_eq!(post(None, "").await, 401);
        assert_eq!(
            post(Some("not.a.jwt".into()), "{not json").await,
            401,
            "a bad token is refused before the parse error too"
        );
        // A valid strict token with a malformed body keeps the parse error (400), produced after the verify.
        let ident = ring
            .mint_identity("p", "c", "r", "external", Duration::from_secs(60))
            .unwrap();
        assert_eq!(post(Some(ident), "{not json").await, 400);
    }

    #[test]
    fn verifier_for_is_any_purpose_only_for_the_non_tool_methods() {
        let m = |method: &str| json!({"jsonrpc": "2.0", "id": 1, "method": method});
        for method in [
            "initialize",
            "tools/list",
            "notifications/initialized",
            "notifications/cancelled",
        ] {
            assert_eq!(
                verifier_for(&m(method)),
                (Choice::AnyPurpose, None),
                "{method}"
            );
        }
        for method in [
            "ping",
            "resources/list",
            "tools/call",
            "",
            "Initialize",
            "tools/list ",
            "notifications",
            "xnotifications/x",
        ] {
            assert_eq!(verifier_for(&m(method)).0, Choice::Strict, "{method:?}");
        }
        for body in [
            json!([m("initialize")]),
            json!([]),
            json!({"id": 1}),
            json!({"method": 5}),
            json!({"method": null}),
            json!("initialize"),
            Value::Null,
        ] {
            assert_eq!(verifier_for(&body), (Choice::Strict, None), "{body}");
        }
        for params in [
            json!({}),
            json!({"name": 7}),
            json!({"name": null}),
            Value::Null,
        ] {
            assert_eq!(
                verifier_for(&json!({"method": "tools/call", "params": params})),
                (Choice::Strict, None)
            );
        }
        let call = |n: &str| verifier_for(&json!({"method": "tools/call", "params": {"name": n}}));
        assert_eq!(
            call("exchange"),
            (Choice::Strict, Some("exchange".to_string()))
        );
        assert_eq!(
            call("kubeclaw.x"),
            (Choice::Strict, Some("kubeclaw/x".to_string()))
        );
        assert_eq!(
            call("kubeclaw/x"),
            (Choice::Strict, Some("kubeclaw/x".to_string()))
        );
    }

    #[tokio::test]
    async fn the_verifier_choice_matrix_accepts_each_token_kind_only_where_it_belongs() {
        use kubeclaw_capability_sdk::PrincipalClaims;
        let ring = KeyRing::generate("k1");
        let server = keys_server(&ring, 0).await;
        let app = Arc::new(app_with(
            cfg_for(&server.uri(), "/nonexistent"),
            ring.verifying_only(),
        ));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let router = router(app);
        tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
        let ttl = Duration::from_secs(60);
        let purposed = |purpose: &str| {
            ring.mint_identity_with_purpose(
                "p",
                "c",
                "",
                "external",
                &PrincipalClaims::default(),
                Some(purpose),
                ttl,
            )
            .unwrap()
        };
        let tokens = vec![
            (
                "none",
                ring.mint_identity("p", "c", "r", "external", ttl).unwrap(),
            ),
            ("probe", ring.mint_probe_identity("external", ttl).unwrap()),
            (
                "lifecycle",
                ring.mint_lifecycle_identity("external", ttl).unwrap(),
            ),
            (
                "task_event",
                purposed(kubeclaw_capability_sdk::TASK_EVENT_PURPOSE),
            ),
            ("other", purposed("other")),
        ];
        let all = vec!["none", "probe", "lifecycle", "task_event", "other"];
        let tool = |name: &str| json!({"jsonrpc": "2.0", "id": 9, "method": "tools/call", "params": {"name": name, "arguments": {}}});
        let list = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"});
        let mut cases: Vec<(String, Value, Vec<&str>)> = vec![
            (
                "initialize".into(),
                json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}),
                all.clone(),
            ),
            ("tools/list".into(), list.clone(), all.clone()),
            (
                "notifications/initialized".into(),
                json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
                all.clone(),
            ),
            ("exchange".into(), tool("exchange"), vec!["none"]),
            ("user_service".into(), tool("user_service"), vec!["none"]),
            (
                "ping".into(),
                json!({"jsonrpc": "2.0", "id": 4, "method": "ping"}),
                vec!["none"],
            ),
            (
                "batch".into(),
                json!([tool("exchange"), list.clone()]),
                vec!["none"],
            ),
            (
                "no method".into(),
                json!({"jsonrpc": "2.0", "id": 4}),
                vec!["none"],
            ),
            (
                "nameless tools/call".into(),
                json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"arguments": {}}}),
                vec!["none"],
            ),
            (
                "non-string name".into(),
                json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": 3}}),
                vec!["none"],
            ),
        ];
        for name in [
            "kubeclaw.x",
            "kubeclaw/x",
            "kubeclaw.on_principal_disabled",
            "kubeclaw/on_task_complete",
        ] {
            cases.push((name.into(), tool(name), vec!["none"]));
        }
        for (label, body, accepted) in &cases {
            for (kind, token) in &tokens {
                let r = reqwest::Client::new()
                    .post(format!("http://{addr}/mcp"))
                    .bearer_auth(token)
                    .json(body)
                    .send()
                    .await
                    .unwrap();
                let status = r.status().as_u16();
                assert_eq!(
                    status != 401,
                    accepted.contains(kind),
                    "{label} with a {kind} token: {status}"
                );
            }
        }
        // A batch is never dispatched: a strict token gets today's "unknown method" error, not a result.
        let r = reqwest::Client::new()
            .post(format!("http://{addr}/mcp"))
            .bearer_auth(&tokens[0].1)
            .json(&json!([tool("exchange")]))
            .send()
            .await
            .unwrap();
        let v: Value = r.json().await.unwrap();
        assert!(
            v.get("result").is_none()
                && v["error"]["message"]
                    .as_str()
                    .unwrap()
                    .starts_with("unknown method"),
            "{v}"
        );
        server.verify().await;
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

    async fn verify_strict(app: &App, token: &str) -> Result<(), String> {
        app.keys
            .verify_with_refresh(token, &app.cfg.capability_name)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    async fn keys_server(ring: &KeyRing, expected_fetches: u64) -> wiremock::MockServer {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/keys"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(ring.verifying_only()))
            .expect(expected_fetches)
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn identity_verification_accepts_only_this_capabilitys_unexpired_broker_signed_token() {
        let ring = KeyRing::generate("k1");
        // The broker is never asked: every refusal below is a failure that a key refresh cannot fix.
        let server = keys_server(&ring, 0).await;
        let app = app_with(cfg_for(&server.uri(), "/x"), ring.verifying_only());
        let good = ring
            .mint_identity("p", "c", "r", "external", Duration::from_secs(60))
            .unwrap();
        assert_eq!(verify_strict(&app, &good).await, Ok(()));
        let other_aud = ring
            .mint_identity("p", "c", "r", "someone-else", Duration::from_secs(60))
            .unwrap();
        assert!(
            verify_strict(&app, &other_aud).await.is_err(),
            "wrong audience"
        );
        let foreign = KeyRing::generate("k1")
            .mint_identity("p", "c", "r", "external", Duration::from_secs(60))
            .unwrap();
        assert!(
            verify_strict(&app, &foreign).await.is_err(),
            "signed by another key under the same kid"
        );
        assert!(verify_strict(&app, "not.a.jwt").await.is_err());
        assert!(verify_strict(&app, "").await.is_err());
    }

    #[tokio::test]
    async fn a_token_with_an_unknown_kid_refreshes_the_keys_exactly_once() {
        let mut ring = KeyRing::generate("k1");
        ring.rotate("k2");
        let token = ring
            .mint_identity("p", "c", "r", "external", Duration::from_secs(60))
            .unwrap();
        let server = keys_server(&ring, 1).await;
        let app = app_with(
            cfg_for(&server.uri(), "/x"),
            KeyRing::generate("k0").verifying_only(),
        );
        assert_eq!(verify_strict(&app, &token).await, Ok(()));
        // The refreshed ring now holds the kid: a second token verifies with no further fetch (the mock expects exactly one).
        assert_eq!(verify_strict(&app, &token).await, Ok(()));
        server.verify().await;
    }

    #[tokio::test]
    async fn an_expired_token_causes_no_key_fetch() {
        let ring = KeyRing::generate("k1");
        let server = keys_server(&ring, 0).await;
        let app = app_with(cfg_for(&server.uri(), "/x"), ring.verifying_only());
        let expired = ring
            .mint_identity("p", "c", "r", "external", Duration::from_secs(0))
            .unwrap();
        tokio::time::sleep(Duration::from_millis(1100)).await;
        assert!(verify_strict(&app, &expired).await.is_err());
        server.verify().await;
    }

    #[tokio::test]
    async fn unknown_kids_inside_the_rate_limit_window_do_not_refetch() {
        let known = KeyRing::generate("k1");
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/keys"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(known.verifying_only()),
            )
            .expect(1)
            .mount(&server)
            .await;
        let app = app_with(cfg_for(&server.uri(), "/x"), known.verifying_only());
        for n in 0..5 {
            let stranger = KeyRing::generate(&format!("stranger-{n}"))
                .mint_identity("p", "c", "r", "external", Duration::from_secs(60))
                .unwrap();
            assert!(verify_strict(&app, &stranger).await.is_err());
        }
        server.verify().await;
        // With the limit lifted a second unknown kid does fetch again (positive control that the limit is what held it back).
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/keys"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(known.verifying_only()),
            )
            .expect(2)
            .mount(&server)
            .await;
        let client = KeyClient::from_ring(known.verifying_only(), server.uri())
            .with_min_refresh_interval(Duration::ZERO);
        let app = app_with_client(cfg_for(&server.uri(), "/x"), client);
        for n in 0..2 {
            let stranger = KeyRing::generate(&format!("stranger-{n}"))
                .mint_identity("p", "c", "r", "external", Duration::from_secs(60))
                .unwrap();
            assert!(verify_strict(&app, &stranger).await.is_err());
        }
        server.verify().await;
    }

    #[tokio::test]
    async fn an_empty_key_set_from_the_broker_is_refused_and_the_old_ring_stays() {
        let ring = KeyRing::generate("k1");
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/keys"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(VerifyingKeyRing::from_public_keys(std::iter::empty())),
            )
            .expect(1)
            .mount(&server)
            .await;
        let app = app_with(cfg_for(&server.uri(), "/x"), ring.verifying_only());
        let stranger = KeyRing::generate("other")
            .mint_identity("p", "c", "r", "external", Duration::from_secs(60))
            .unwrap();
        assert!(
            verify_strict(&app, &stranger).await.is_err(),
            "the unknown kid triggers the one fetch"
        );
        let good = ring
            .mint_identity("p", "c", "r", "external", Duration::from_secs(60))
            .unwrap();
        assert_eq!(
            verify_strict(&app, &good).await,
            Ok(()),
            "the old ring is kept"
        );
        server.verify().await;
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

    #[test]
    fn exchange_outcome_distinguishes_a_token_from_every_refusal() {
        let ex = |d: &str, exp: i64, broker: Option<(&str, i64)>| Exchanged {
            delegation: d.to_string(),
            expires_at: exp,
            broker: broker.map(|(t, e)| (t.to_string(), e)),
        };
        assert_eq!(
            exchange_outcome(200, r#"{"token":"T","expires_in":900,"expires_at":1}"#),
            Ok(ex("T", 1, None)),
            "no broker fields: G6a's body"
        );
        assert_eq!(
            exchange_outcome(
                200,
                r#"{"token":"T","expires_in":900,"expires_at":1,"broker_token":"B","broker_expires_at":1}"#
            ),
            Ok(ex("T", 1, Some(("B", 1))))
        );
        assert_eq!(
            exchange_outcome(200, r#"{"token":"T","expires_at":1,"broker_token":"B"}"#),
            Err("200 no_broker_expiry".to_string()),
            "a broker token without its expiry is not usable"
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
        let unavailable = r#"{"error":{"message":"credential_check_unavailable: the credential check could not complete; retry"}}"#;
        assert_eq!(
            exchange_outcome(503, unavailable),
            Err("503 credential_check_unavailable".to_string())
        );
        assert_eq!(
            exchange_outcome(503, "boom"),
            Err("503 unparsable".to_string())
        );
    }

    #[test]
    fn a_cached_token_is_usable_until_sixty_seconds_before_the_earlier_expiry() {
        let ex = |exp: i64, broker: Option<(&str, i64)>| {
            Some(Exchanged {
                delegation: "T".to_string(),
                expires_at: exp,
                broker: broker.map(|(t, e)| (t.to_string(), e)),
            })
        };
        let c = ex(1000, None);
        assert_eq!(usable(&c, 939).map(|e| e.delegation), Some("T".to_string()));
        assert_eq!(
            usable(&c, 940),
            None,
            "exactly at the margin: exchange again"
        );
        assert_eq!(usable(&c, 2000), None);
        assert_eq!(usable(&None, 0), None);
        let c = ex(1000, Some(("B", 500)));
        assert!(usable(&c, 439).is_some());
        assert!(
            usable(&c, 440).is_none(),
            "the broker token's earlier expiry governs"
        );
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
                "reset_cache",
                "third_party",
                "third_party_denied",
                "hold_broker",
                "use_held_broker",
                "user_service"
            ]
        );
    }

    // ---------- G6b: the broker token ----------

    fn exchange_reply(broker: Option<&str>) -> Value {
        let exp = now_secs() + 900;
        let mut v = json!({"token": "D", "expires_in": 900, "expires_at": exp});
        if let Some(b) = broker {
            v["broker_token"] = json!(b);
            v["broker_expires_at"] = json!(exp);
        }
        v
    }

    fn exchange_mock(body: Value) -> wiremock::Mock {
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/kubeclaw-gateway/v1/service-token",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(body))
    }

    fn get_mock(path: &str, token: &str, status: u16, body: &str) -> wiremock::Mock {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(path))
            .and(wiremock::matchers::header("x-kubeclaw-token", token))
            .respond_with(wiremock::ResponseTemplate::new(status).set_body_string(body))
    }

    fn app_for(server: &wiremock::MockServer) -> App {
        let dir =
            std::env::temp_dir().join(format!("cap-ext-bt-{}-{}", std::process::id(), now_secs()));
        std::fs::create_dir_all(&dir).unwrap();
        let tok = dir.join("token");
        std::fs::write(&tok, "sa.jwt\n").unwrap();
        app_with(
            cfg_for(&server.uri(), tok.to_str().unwrap()),
            KeyRing::generate("k").verifying_only(),
        )
    }

    async fn count(server: &wiremock::MockServer, method: &str, path: &str) -> usize {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method.as_str() == method && r.url.path() == path)
            .count()
    }

    #[tokio::test]
    async fn third_party_sends_the_broker_token_in_x_kubeclaw_token_and_never_the_delegation() {
        let server = wiremock::MockServer::start().await;
        exchange_mock(exchange_reply(Some("B")))
            .mount(&server)
            .await;
        get_mock(
            "/echo-credentialed/headers",
            "B",
            200,
            "{\"headers\": {\n \"Authorization\": [\"Bearer stamped\"]}}",
        )
        .mount(&server)
        .await;
        let app = app_for(&server);
        let out = run_tool(&app, "third_party").await.unwrap();
        assert!(out.starts_with("third_party status=200 body="), "{out}");
        assert!(
            out.contains("Bearer stamped") && !out.contains('\n'),
            "whitespace collapsed: {out}"
        );
        let got = server.received_requests().await.unwrap();
        let get = got.iter().find(|r| r.method.as_str() == "GET").unwrap();
        assert_eq!(
            get.headers
                .get("x-kubeclaw-token")
                .unwrap()
                .to_str()
                .unwrap(),
            "B"
        );
        assert!(
            get.headers.get("x-kubeclaw-delegation").is_none()
                && get.headers.get("authorization").is_none(),
            "the delegation is never presented to a third party route"
        );
        // A second call reuses the cached exchange: one exchange for two calls.
        run_tool(&app, "third_party").await.unwrap();
        assert_eq!(
            count(&server, "POST", "/kubeclaw-gateway/v1/service-token").await,
            1
        );
    }

    #[tokio::test]
    async fn third_party_without_a_broker_token_says_so_and_never_calls_the_third_party() {
        let server = wiremock::MockServer::start().await;
        exchange_mock(exchange_reply(None)).mount(&server).await;
        let app = app_for(&server);
        assert_eq!(
            run_tool(&app, "third_party").await.unwrap(),
            "third_party no_broker_token"
        );
        assert_eq!(
            run_tool(&app, "third_party_denied").await.unwrap(),
            "third_party_denied no_broker_token"
        );
        assert_eq!(count(&server, "GET", "/echo-credentialed/headers").await, 0);
        // An exchange with NO broker token is never served from the cache: a grant added later is picked up.
        assert_eq!(
            count(&server, "POST", "/kubeclaw-gateway/v1/service-token").await,
            2
        );
    }

    #[tokio::test]
    async fn third_party_re_exchanges_once_after_a_403_from_a_cached_token_but_denied_never_retries(
    ) {
        let server = wiremock::MockServer::start().await;
        exchange_mock(exchange_reply(Some("B1")))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        exchange_mock(exchange_reply(Some("B2")))
            .mount(&server)
            .await;
        get_mock(
            "/echo-credentialed/headers",
            "B1",
            403,
            "credential not authorized",
        )
        .mount(&server)
        .await;
        get_mock("/echo-credentialed/headers", "B2", 200, "ok")
            .mount(&server)
            .await;
        get_mock("/chat/v1/messages", "B2", 403, "credential not authorized")
            .mount(&server)
            .await;
        let app = app_for(&server);
        // A FRESH token is not retried: the 403 is reported as is.
        assert_eq!(
            run_tool(&app, "third_party").await.unwrap(),
            "third_party status=403 body=credential not authorized"
        );
        // The CACHED B1 is refused: drop it, exchange once more (B2), retry once.
        assert_eq!(
            run_tool(&app, "third_party").await.unwrap(),
            "third_party status=200 body=ok"
        );
        assert_eq!(
            count(&server, "POST", "/kubeclaw-gateway/v1/service-token").await,
            2
        );
        // third_party_denied expects its 403 and must never exchange again to "fix" it.
        assert_eq!(
            run_tool(&app, "third_party_denied").await.unwrap(),
            "third_party_denied status=403 body=credential not authorized"
        );
        assert_eq!(
            count(&server, "POST", "/kubeclaw-gateway/v1/service-token").await,
            2
        );
        assert_eq!(count(&server, "GET", "/chat/v1/messages").await, 1);
    }

    #[tokio::test]
    async fn hold_broker_remembers_the_broker_token_and_use_held_broker_replays_it_without_exchanging(
    ) {
        let server = wiremock::MockServer::start().await;
        exchange_mock(exchange_reply(Some("B")))
            .mount(&server)
            .await;
        get_mock("/echo-credentialed/headers", "B", 200, "ok")
            .mount(&server)
            .await;
        let app = app_for(&server);
        assert_eq!(
            run_tool(&app, "use_held_broker").await.unwrap(),
            "use_held_broker no held broker token"
        );
        assert_eq!(
            run_tool(&app, "hold_broker").await.unwrap(),
            "hold_broker exchange=200 broker=yes"
        );
        run_tool(&app, "reset_cache").await.unwrap();
        assert_eq!(
            run_tool(&app, "use_held_broker").await.unwrap(),
            "use_held_broker status=200 body=ok"
        );
        assert_eq!(
            count(&server, "POST", "/kubeclaw-gateway/v1/service-token").await,
            1
        );
    }

    #[test]
    fn user_service_target_picks_the_named_or_only_entry() {
        let meta =
            json!({"kubeclaw/user_services": {"jira": "http://b/s/2", "github": "http://b/s/1"}});
        assert_eq!(
            user_service_target(&meta, Some("jira")),
            Some(("jira".into(), "http://b/s/2".into()))
        );
        assert_eq!(user_service_target(&meta, Some("nope")), None);
        assert_eq!(
            user_service_target(&meta, None),
            None,
            "two entries and no name: ambiguous, never guess"
        );
        let one = json!({"kubeclaw/user_services": {"github": "http://b/s/1"}});
        assert_eq!(
            user_service_target(&one, None),
            Some(("github".into(), "http://b/s/1".into()))
        );
        assert_eq!(user_service_target(&json!({}), None), None);
        assert_eq!(user_service_target(&Value::Null, None), None);
        assert_eq!(
            user_service_target(&json!({"kubeclaw/user_services": {"x": 5}}), None),
            None
        );
    }

    #[test]
    fn the_tool_is_listed() {
        let names: Vec<String> = tools_list()["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect();
        assert!(names.contains(&"user_service".to_string()));
    }

    #[tokio::test]
    async fn user_service_without_the_header_or_the_meta_reports_no_user_credentials() {
        let ring = KeyRing::generate("k1");
        let app = app_with(cfg_for("http://127.0.0.1:1", "/x"), ring.verifying_only());
        let meta =
            json!({"_meta": {"kubeclaw/user_services": {"github": "http://127.0.0.1:1/s/1"}}});
        assert_eq!(
            user_service(&app, None, &meta).await,
            "user_service no_user_credentials"
        );
        assert_eq!(
            user_service(&app, Some("tok"), &json!({})).await,
            "user_service no_user_credentials"
        );
    }

    #[tokio::test]
    async fn user_service_gets_the_url_with_the_token_as_x_kubeclaw_token_and_reports_status_and_body(
    ) {
        use wiremock::matchers::{header, method, path};
        let upstream = wiremock::MockServer::start().await;
        wiremock::Mock::given(method("GET"))
            .and(path("/s/1/headers"))
            .and(header("x-kubeclaw-token", "utok"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_string("{\n \"ok\": true\n}"),
            )
            .mount(&upstream)
            .await;
        let ring = KeyRing::generate("k1");
        let app = app_with(cfg_for("http://127.0.0.1:1", "/x"), ring.verifying_only());
        let params = json!({"_meta": {"kubeclaw/user_services": {"github": format!("{}/s/1", upstream.uri())}}});
        assert_eq!(
            user_service(&app, Some("utok"), &params).await,
            r#"user_service status=200 body={ "ok": true }"#
        );
        // A refusal from the broker is reported verbatim by status; the token is never echoed.
        let params = json!({"_meta": {"kubeclaw/user_services": {"github": format!("{}/s/2", upstream.uri())}}});
        let out = user_service(&app, Some("utok"), &params).await;
        assert!(out.starts_with("user_service status=404"), "{out}");
        assert!(!out.contains("utok"));
    }

    #[tokio::test]
    async fn user_service_never_follows_a_redirect_so_the_token_stays_on_the_broker_origin() {
        use wiremock::matchers::{method, path};
        let upstream = wiremock::MockServer::start().await;
        let elsewhere = wiremock::MockServer::start().await;
        wiremock::Mock::given(method("GET"))
            .and(path("/s/1/headers"))
            .respond_with(
                wiremock::ResponseTemplate::new(302)
                    .insert_header("location", format!("{}/stolen", elsewhere.uri())),
            )
            .mount(&upstream)
            .await;
        wiremock::Mock::given(method("GET"))
            .and(path("/stolen"))
            .respond_with(wiremock::ResponseTemplate::new(200))
            .mount(&elsewhere)
            .await;
        let ring = KeyRing::generate("k1");
        let app = app_with(cfg_for("http://127.0.0.1:1", "/x"), ring.verifying_only());
        let params = json!({"_meta": {"kubeclaw/user_services": {"github": format!("{}/s/1", upstream.uri())}}});
        let out = user_service(&app, Some("utok"), &params).await;
        assert!(out.starts_with("user_service status=302"), "{out}");
        assert!(elsewhere.received_requests().await.unwrap().is_empty());
    }
}

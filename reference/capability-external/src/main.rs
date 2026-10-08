//! capability-external: a throwaway e2e VEHICLE (docs/specs/2026-10-07-v2-workload-identity.md SD13) for a capability that
//! runs in its OWN namespace and obtains its gateway credential by EXCHANGING its projected ServiceAccount token. It is
//! not a template for production capabilities and it deliberately does not verify the coordinator's identity token (the
//! reference NetworkPolicy under test is what restricts who can reach it).
//!
//! Tools (each returns one line of text the e2e asserts on):
//!   exchange        POST the projected token to /kubeclaw-gateway/v1/service-token -> `exchange=<status> [<code>]`
//!   hold            exchange and remember the delegation -> `hold exchange=<status> [<code>]`
//!   use_held        POST /v1/messages with the held delegation -> `use_held llm=<status> [<code>]`
//!   llm_as_service  exchange, then /v1/messages -> `exchange=<status> llm=<status> [<code>]`
//!   direct_llm      TCP-connect to the mock LLM directly -> `direct_llm connected | could not connect`
use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;

struct Config {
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

/// `Ok(delegation)` for a 200 with a token, else `Err("<status> <code>")`.
fn exchange_outcome(status: u16, body: &str) -> Result<String, String> {
    if status == 200 {
        if let Some(t) = serde_json::from_str::<Value>(body)
            .ok()
            .and_then(|v| v["token"].as_str().map(str::to_string))
        {
            return Ok(t);
        }
        return Err("200 no_token".to_string());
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
    ]})
}

fn text_result(text: String) -> Value {
    json!({"content": [{"type": "text", "text": text}], "isError": false})
}

async fn exchange(app: &App) -> Result<String, String> {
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

async fn run_tool(app: &App, tool: &str) -> Result<String, String> {
    match tool {
        "exchange" => Ok(match exchange(app).await {
            Ok(_) => "exchange=200".to_string(),
            Err(e) => format!("exchange={e}"),
        }),
        "hold" => Ok(match exchange(app).await {
            Ok(t) => {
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
        "llm_as_service" => Ok(match exchange(app).await {
            Err(e) => format!("exchange={e}"),
            Ok(t) => format!("exchange=200 llm={}", call_llm(app, &t).await?),
        }),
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

async fn mcp(State(app): State<Arc<App>>, Json(req): Json<Value>) -> Json<Value> {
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
    let app = Arc::new(App {
        cfg,
        http,
        held: Mutex::new(None),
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
            Ok("T".to_string())
        );
        assert_eq!(exchange_outcome(200, "{}"), Err("200 no_token".to_string()));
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
    fn the_tool_list_names_the_five_tools_the_e2e_calls() {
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
                "direct_llm"
            ]
        );
    }

    #[tokio::test]
    async fn an_unknown_tool_is_an_error_not_a_silent_ok() {
        let app = App {
            cfg: Config {
                token_path: "/nonexistent".into(),
                exchange_url: "http://127.0.0.1:1/x".into(),
                gateway_url: "http://127.0.0.1:1".into(),
                model: "m".into(),
                direct_llm_addr: "127.0.0.1:1".into(),
                bind: "127.0.0.1:0".into(),
            },
            http: reqwest::Client::new(),
            held: Mutex::new(None),
        };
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
}

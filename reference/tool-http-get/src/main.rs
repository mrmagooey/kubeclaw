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

/// Upstream failures (4xx/5xx, connection errors) are reported as a normal
/// `CallToolResult` with `isError: true`, not as a process failure — the
/// GET happened, it just didn't succeed, and the model should see why.
/// Only invocation-level problems (bad JSON in, missing token) are process
/// failures (non-zero exit).
async fn do_get(
    base_url: &str,
    path: &str,
    token: &str,
    client: &reqwest::Client,
) -> CallToolResult {
    let url = format!("{base_url}{path}");
    match client.get(&url).bearer_auth(token).send().await {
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
                text: format!("request failed: {e}"),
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
    let base_url = std::env::var(BASE_URL_ENV).with_context(|| {
        format!("{BASE_URL_ENV} not set — expected from the credential catalog")
    })?;
    let path = invocation
        .arguments
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or("/")
        .to_string();

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .context("building HTTP client")?;
    let result = do_get(&base_url, &path, &token, &client).await;

    println!("{}", serde_json::to_string(&result)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn successful_get_returns_non_error_result_with_body() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/status"))
            .respond_with(ResponseTemplate::new(200).set_body_string("all good"))
            .mount(&server)
            .await;

        let client = reqwest::Client::new();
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

        let client = reqwest::Client::new();
        let result = do_get(&server.uri(), "/status", "tok", &client).await;

        assert!(result.is_error);
        assert!(result.content[0].text.contains("503"));
    }

    #[test]
    fn missing_token_file_is_a_readable_error_not_a_panic() {
        let err = read_token("/no/such/path/token").unwrap_err();
        assert!(err.to_string().contains("/no/such/path/token"));
    }
}

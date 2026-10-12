//! Reference vehicle for tools that use a `user_services` manifest (docs/specs/2026-10-10-v2-secret-backends.md §5.1).
//!
//! The coordinator resolves the model's `service` argument to one of the caller's own services (or an operator template),
//! mints a broker token carrying that one descriptor, and points `KUBECLAW_SERVICE_URL` at
//! `http://broker:8443/s/<uuid>`. This tool sends ONE request there and prints ONE `CallToolResult`. The credential is
//! stamped by the broker; this process never sees it.
//!
//! The tool deliberately forwards caller-supplied headers untouched (except the capability header, which it owns): the
//! broker is the component that strips `Authorization`, `Host` and the position header, and the e2e suite proves it by
//! sending exactly those headers through this tool. A tool that pre-filtered them would hide a broker regression.

use anyhow::Context;
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::time::Duration;

#[cfg(test)]
mod tests;

const TOKEN_PATH: &str = "/var/run/kubeclaw/token";
const SERVICE_URL_ENV: &str = "KUBECLAW_SERVICE_URL";
/// Must match `crates/broker/src/proxy.rs`'s `TOKEN_HEADER`. A local literal on purpose: this crate stands in for a third-party
/// tool author, who only has the published documentation (see `reference/tool-http-get` for the long form of this argument).
const TOKEN_HEADER: &str = "x-kubeclaw-token";
const MAX_RESPONSE_BYTES: usize = 256 * 1024;
const MAX_REQUEST_BODY_BYTES: usize = 64 * 1024;
const MAX_PATH_BYTES: usize = 2048;
const MAX_HEADERS: usize = 16;
const MAX_HEADER_VALUE_BYTES: usize = 4096;

#[derive(Deserialize)]
struct ToolInvocation {
    #[allow(dead_code)]
    #[serde(default)]
    tool: String,
    arguments: Value,
    #[allow(dead_code)]
    #[serde(default)]
    turn_id: String,
    #[allow(dead_code)]
    #[serde(default)]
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

fn tool_result(text: String, is_error: bool) -> CallToolResult {
    CallToolResult {
        content: vec![ContentBlock {
            kind: "text".into(),
            text,
        }],
        is_error,
    }
}

/// The model-facing arguments. `service` is consumed by the coordinator at dispatch (it picks the descriptor and sets
/// `KUBECLAW_SERVICE_URL`); the tool accepts and ignores it. Unknown fields are refused: fail closed.
#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct Arguments {
    #[allow(dead_code)]
    #[serde(default)]
    service: Option<String>,
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    headers: Option<BTreeMap<String, String>>,
    #[serde(default)]
    body: Option<Value>,
}

#[derive(Debug)]
struct RequestSpec {
    method: Method,
    path: String,
    headers: Vec<(String, String)>,
    /// (content-type, bytes)
    body: Option<(String, Vec<u8>)>,
}

fn valid_header_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 128
        && n.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

/// Validates the model's arguments. An `Err` is shown to the model as an `isError` result (exit 0): bad arguments are a
/// normal tool failure, not a broken tool.
fn parse_arguments(args: &Value) -> Result<RequestSpec, String> {
    let a: Arguments =
        serde_json::from_value(args.clone()).map_err(|e| format!("invalid arguments: {e}"))?;

    let method = match a
        .method
        .as_deref()
        .unwrap_or("GET")
        .to_ascii_uppercase()
        .as_str()
    {
        "GET" => Method::GET,
        "POST" => Method::POST,
        "PUT" => Method::PUT,
        "PATCH" => Method::PATCH,
        "DELETE" => Method::DELETE,
        other => {
            return Err(format!(
                "unsupported method {other:?}; use GET, POST, PUT, PATCH or DELETE"
            ))
        }
    };

    let path = a.path.unwrap_or_else(|| "/".to_string());
    if !path.starts_with('/') {
        return Err("path must start with '/'".to_string());
    }
    if path.len() > MAX_PATH_BYTES {
        return Err(format!("path is longer than {MAX_PATH_BYTES} bytes"));
    }
    if path
        .chars()
        .any(|c| c.is_control() || c == ' ' || c == '#' || c == '\\')
    {
        return Err("path must not contain spaces, control characters, '#' or '\\'".to_string());
    }

    // `/s/<uuid>` + `/../x` would be normalised by the URL parser into a path outside the service base.
    let route = path.split(['?', '#']).next().unwrap_or("");
    if route.split('/').any(|seg| {
        let seg = seg.to_ascii_lowercase();
        matches!(
            seg.as_str(),
            "." | ".." | "%2e" | "%2e%2e" | ".%2e" | "%2e."
        )
    }) {
        return Err("path must not contain '.' or '..' segments".to_string());
    }

    let mut headers = Vec::new();
    if let Some(h) = a.headers {
        if h.len() > MAX_HEADERS {
            return Err(format!("at most {MAX_HEADERS} headers"));
        }
        for (name, value) in h {
            if !valid_header_name(&name) {
                return Err(format!("header name {name:?} is not a valid HTTP token"));
            }
            if name.eq_ignore_ascii_case(TOKEN_HEADER) {
                return Err(
                    "the capability header is set by the tool and cannot be supplied".to_string(),
                );
            }
            if value.len() > MAX_HEADER_VALUE_BYTES
                || value.chars().any(|c| c.is_control() && c != '\t')
            {
                return Err(format!(
                    "header value for {name:?} is too long or has control characters"
                ));
            }
            headers.push((name, value));
        }
    }

    let body = match a.body {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(("text/plain; charset=utf-8".to_string(), s.into_bytes())),
        Some(v) => Some((
            "application/json".to_string(),
            serde_json::to_vec(&v).map_err(|e| format!("body could not be serialised: {e}"))?,
        )),
    };
    if let Some((_, bytes)) = &body {
        if method == Method::GET {
            return Err("GET cannot carry a body".to_string());
        }
        if bytes.len() > MAX_REQUEST_BODY_BYTES {
            return Err(format!(
                "body is longer than {MAX_REQUEST_BODY_BYTES} bytes"
            ));
        }
    }

    Ok(RequestSpec {
        method,
        path,
        headers,
        body,
    })
}

/// The token is a FILE (spec §6.2): env leaks to `ps`, crash dumps and child processes.
fn read_token(path: &str) -> anyhow::Result<String> {
    fs::read_to_string(path)
        .map(|s| s.trim().to_string())
        .with_context(|| format!("reading capability token at {path}"))
}

/// `KUBECLAW_SERVICE_URL` must be present and an http(s) URL. Trailing slashes are dropped so `base + path` never doubles one.
fn service_url(raw: Option<String>) -> anyhow::Result<String> {
    let raw = raw.with_context(|| {
        format!("{SERVICE_URL_ENV} not set - this tool needs a manifest with user_services: true and a resolved service")
    })?;
    let trimmed = raw.trim_end_matches('/').to_string();
    anyhow::ensure!(
        trimmed.starts_with("http://") || trimmed.starts_with("https://"),
        "{SERVICE_URL_ENV} must be an http(s) URL"
    );
    Ok(trimmed)
}

/// No redirects (spec E14): a 3xx from the broker, or through it from the upstream, must surface here. If this client
/// followed it, the redirect target would be dialled from this pod with whatever the response says.
fn build_client() -> anyhow::Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("building HTTP client")
}

async fn do_request(
    base_url: &str,
    spec: &RequestSpec,
    token: &str,
    client: &reqwest::Client,
) -> CallToolResult {
    let url = format!("{base_url}{}", spec.path);
    let mut rb = client.request(spec.method.clone(), &url);
    for (name, value) in &spec.headers {
        rb = rb.header(name.as_str(), value.as_str());
    }
    if let Some((content_type, bytes)) = &spec.body {
        let caller_set_it = spec
            .headers
            .iter()
            .any(|(n, _)| n.eq_ignore_ascii_case("content-type"));
        if !caller_set_it {
            rb = rb.header(reqwest::header::CONTENT_TYPE, content_type.as_str());
        }
        rb = rb.body(bytes.clone());
    }
    rb = rb.header(TOKEN_HEADER, token);

    let mut resp = match rb.send().await {
        Ok(r) => r,
        Err(e) => return tool_result(format!("request failed: {e}"), true),
    };
    let status = resp.status();
    let mut buf: Vec<u8> = Vec::new();
    let mut truncated = false;
    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                let room = MAX_RESPONSE_BYTES - buf.len();
                if chunk.len() > room {
                    buf.extend_from_slice(&chunk[..room]);
                    truncated = true;
                    break;
                }
                buf.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(e) => return tool_result(format!("reading the response failed: {e}"), true),
        }
    }
    let mut text = String::from_utf8_lossy(&buf).into_owned();
    if truncated {
        text.push_str(&format!(
            "\n[response truncated at {MAX_RESPONSE_BYTES} bytes]"
        ));
    }
    if status.is_success() {
        tool_result(text, false)
    } else {
        tool_result(format!("upstream returned {status}: {text}"), true)
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut input = String::new();
    std::io::stdin()
        .read_to_string(&mut input)
        .context("reading invocation from stdin")?;
    let invocation: ToolInvocation =
        serde_json::from_str(&input).context("parsing invocation JSON")?;

    let token = read_token(TOKEN_PATH)?;
    let base_url = service_url(std::env::var(SERVICE_URL_ENV).ok())?;

    let result = match parse_arguments(&invocation.arguments) {
        Ok(spec) => do_request(&base_url, &spec, &token, &build_client()?).await,
        Err(message) => tool_result(message, true),
    };
    println!("{}", serde_json::to_string(&result)?);
    Ok(())
}

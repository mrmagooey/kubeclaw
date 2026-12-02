use clap::Parser;
use kubeclaw_capability_sdk::KeyRing;
use kubeclaw_conformance_capability::{run_capability_suite, SuiteConfig};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

/// Runs the KubeClaw capability conformance suite against an MCP endpoint.
/// Default mode generates a key ring (kid conformance-1), serves GET /keys on --keys-bind (point the capability's
/// KUBECLAW_BROKER_URL at it) and signs every token itself. --signing-key-file loads an existing ring instead and
/// serves nothing: TEST ENVIRONMENTS ONLY, never a production signing key. C12 (rotation) is SKIPped in that mode.
#[derive(Parser, Debug)]
#[command(name = "kubeclaw-conformance-capability", version)]
struct Args {
    /// The capability's MCP endpoint, e.g. http://127.0.0.1:8080/mcp
    #[arg(long)]
    url: String,
    /// The capability's registered name (the token audience)
    #[arg(long)]
    audience: String,
    /// Where to serve GET /keys (default 127.0.0.1:9100); ignored with --signing-key-file
    #[arg(long)]
    keys_bind: Option<String>,
    /// Keyring JSON of an existing test environment (file mode 0440/0600). Test environments only.
    #[arg(long)]
    signing_key_file: Option<PathBuf>,
    /// A tool to call for C5 (unqualified name)
    #[arg(long)]
    tool: Option<String>,
    /// JSON arguments for --tool (default {})
    #[arg(long, requires = "tool")]
    arguments: Option<String>,
    /// Opt in to C17: call this hook (`kubeclaw.on_attachment`/`kubeclaw.on_turn_pre`/`kubeclaw.on_turn_post`/`kubeclaw.on_tool_result`/`kubeclaw.on_tool_call`/`kubeclaw.on_turn_reply`/`kubeclaw.on_task_complete`, or the `/` spelling) with a built-in sample payload
    #[arg(long, value_parser = parse_hook)]
    hook: Option<String>,
    #[arg(long, default_value_t = 60)]
    wait_secs: u64,
}

const DEFAULT_KEYS_BIND: &str = "127.0.0.1:9100";

fn validate_url(s: &str) -> Result<reqwest::Url, String> {
    let u = reqwest::Url::parse(s).map_err(|e| e.to_string())?;
    match u.scheme() {
        "http" | "https" => Ok(u),
        other => Err(format!("unsupported scheme {other}")),
    }
}

/// True when --keys-bind was given but will be ignored (--signing-key-file serves no /keys).
fn keys_bind_ignored(a: &Args) -> bool {
    a.signing_key_file.is_some() && a.keys_bind.is_some()
}

fn parse_hook(s: &str) -> Result<String, String> {
    use kubeclaw_conformance_capability::hook_sample::{
        is_attachment_hook, is_tool_call_hook, is_tool_result_hook, is_turn_post_hook, is_turn_pre_hook,
        is_task_complete_hook, is_turn_reply_hook,
    };
    if is_attachment_hook(s) || is_turn_pre_hook(s) || is_turn_post_hook(s) || is_tool_result_hook(s) || is_tool_call_hook(s) || is_turn_reply_hook(s) || is_task_complete_hook(s) {
        Ok(s.to_string())
    } else {
        Err("--hook accepts only kubeclaw.on_attachment, kubeclaw/on_attachment, \
             kubeclaw.on_turn_pre, kubeclaw/on_turn_pre, kubeclaw.on_turn_post, kubeclaw/on_turn_post, kubeclaw.on_tool_result, kubeclaw/on_tool_result, kubeclaw.on_tool_call, kubeclaw/on_tool_call, kubeclaw.on_turn_reply, kubeclaw/on_turn_reply, kubeclaw.on_task_complete or kubeclaw/on_task_complete"
            .into())
    }
}

fn parse_arguments(s: &str) -> Result<serde_json::Value, String> {
    serde_json::from_str(s).map_err(|e| format!("--arguments is not valid JSON: {e}"))
}

#[tokio::main]
async fn main() {
    let args = Args::parse(); // clap exits 2 on usage errors
    if let Err(e) = validate_url(&args.url) {
        eprintln!(
            "--url must be an absolute http(s) URL, got {}: {e}",
            args.url
        );
        std::process::exit(2)
    }
    if keys_bind_ignored(&args) {
        eprintln!("note: --keys-bind is ignored in --signing-key-file mode (no /keys is served)");
    }
    let keys_bind = args.keys_bind.as_deref().unwrap_or(DEFAULT_KEYS_BIND);
    let tool = match (
        &args.tool,
        args.arguments.as_deref().map(parse_arguments).transpose(),
    ) {
        (Some(t), Ok(a)) => Some((t.clone(), a.unwrap_or_else(|| serde_json::json!({})))),
        (None, Ok(_)) => None,
        (_, Err(e)) => {
            eprintln!("{e}");
            std::process::exit(2)
        }
    };
    let (ring, listener) = match &args.signing_key_file {
        Some(p) => match KeyRing::load(p) {
            Ok(r) => (r, None),
            Err(e) => {
                eprintln!("cannot load --signing-key-file: {e}");
                std::process::exit(2)
            }
        },
        None => match tokio::net::TcpListener::bind(keys_bind).await {
            Ok(l) => (KeyRing::generate("conformance-1"), Some(l)),
            Err(e) => {
                eprintln!("cannot bind --keys-bind {}: {e}", keys_bind);
                std::process::exit(2)
            }
        },
    };
    let report = run_capability_suite(SuiteConfig {
        url: args.url,
        audience: args.audience,
        ring: Arc::new(Mutex::new(ring)),
        keys_listener: listener,
        tool,
        hook: args.hook,
        wait: Duration::from_secs(args.wait_secs),
    })
    .await;
    println!("{}", report.render());
    std::process::exit(report.exit_code());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_url_and_audience() {
        assert!(Args::try_parse_from(["x"]).is_err());
        assert!(Args::try_parse_from(["x", "--url", "u"]).is_err());
        assert!(Args::try_parse_from(["x", "--audience", "a"]).is_err());
    }

    #[test]
    fn defaults() {
        let a = Args::try_parse_from(["x", "--url", "u", "--audience", "a"]).unwrap();
        assert!(a.keys_bind.is_none());
        assert_eq!(a.wait_secs, 60);
        assert!(a.tool.is_none() && a.arguments.is_none() && a.signing_key_file.is_none());
    }

    #[test]
    fn arguments_requires_tool() {
        let base = ["x", "--url", "u", "--audience", "a"];
        let mut v = base.to_vec();
        v.extend(["--arguments", "{}"]);
        assert!(Args::try_parse_from(v).is_err());
        let mut v = base.to_vec();
        v.extend(["--tool", "t", "--arguments", "{}"]);
        assert!(Args::try_parse_from(v).is_ok());
    }

    #[test]
    fn hook_accepts_either_attachment_or_turn_pre_spelling_only() {
        let base = ["x", "--url", "u", "--audience", "a"];
        for ok in [
            "kubeclaw.on_attachment",
            "kubeclaw/on_attachment",
            "kubeclaw.on_turn_pre",
            "kubeclaw/on_turn_pre",
            "kubeclaw.on_turn_post",
            "kubeclaw/on_turn_post",
            "kubeclaw.on_tool_result",
            "kubeclaw/on_tool_result",
            "kubeclaw.on_turn_reply",
            "kubeclaw/on_turn_reply",
            "kubeclaw.on_tool_call",
            "kubeclaw/on_tool_call",
        ] {
            let mut v = base.to_vec();
            v.extend(["--hook", ok]);
            assert_eq!(Args::try_parse_from(v).unwrap().hook.as_deref(), Some(ok));
        }
        for bad in ["on_attachment", "on_turn_pre", "kubeclaw.on_principal_erased", ""] {
            let mut v = base.to_vec();
            v.extend(["--hook", bad]);
            assert!(Args::try_parse_from(v).is_err(), "{bad}");
        }
    }

    #[test]
    fn parse_arguments_cases() {
        assert_eq!(
            parse_arguments("{\"a\":1}").unwrap(),
            serde_json::json!({"a": 1})
        );
        assert!(parse_arguments("nope").is_err());
    }

    #[test]
    fn url_validation() {
        assert!(validate_url("http://127.0.0.1:8080/mcp").is_ok());
        assert!(validate_url("https://x/mcp").is_ok());
        assert!(validate_url("127.0.0.1:8080/mcp").is_err());
        assert!(validate_url("ftp://x/mcp").is_err());
        assert!(validate_url("nope").is_err());
    }

    #[test]
    fn keys_bind_ignored_decision() {
        let p = |v: &[&str]| {
            let mut a = vec!["x", "--url", "u", "--audience", "a"];
            a.extend(v);
            Args::try_parse_from(a).unwrap()
        };
        assert!(keys_bind_ignored(&p(&[
            "--signing-key-file",
            "f",
            "--keys-bind",
            "1.2.3.4:5"
        ])));
        assert!(!keys_bind_ignored(&p(&["--signing-key-file", "f"])));
        assert!(!keys_bind_ignored(&p(&["--keys-bind", "1.2.3.4:5"])));
    }
}

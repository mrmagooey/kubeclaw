use clap::Parser;
use kubeclaw_broker::KeyRing;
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
    #[arg(long, default_value = "127.0.0.1:9100")]
    keys_bind: String,
    /// Keyring JSON of an existing test environment (file mode 0440/0600). Test environments only.
    #[arg(long)]
    signing_key_file: Option<PathBuf>,
    /// A tool to call for C5 (unqualified name)
    #[arg(long)]
    tool: Option<String>,
    /// JSON arguments for --tool (default {})
    #[arg(long, requires = "tool")]
    arguments: Option<String>,
    #[arg(long, default_value_t = 60)]
    wait_secs: u64,
}

fn parse_arguments(s: &str) -> Result<serde_json::Value, String> {
    serde_json::from_str(s).map_err(|e| format!("--arguments is not valid JSON: {e}"))
}

#[tokio::main]
async fn main() {
    let args = Args::parse(); // clap exits 2 on usage errors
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
        None => match tokio::net::TcpListener::bind(&args.keys_bind).await {
            Ok(l) => (KeyRing::generate("conformance-1"), Some(l)),
            Err(e) => {
                eprintln!("cannot bind --keys-bind {}: {e}", args.keys_bind);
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
        assert_eq!(a.keys_bind, "127.0.0.1:9100");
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
    fn parse_arguments_cases() {
        assert_eq!(
            parse_arguments("{\"a\":1}").unwrap(),
            serde_json::json!({"a": 1})
        );
        assert!(parse_arguments("nope").is_err());
    }
}

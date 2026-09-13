use conformance_tool::{run_tool, ToolOutcome, ToolRunRequest};
use std::time::Duration;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let image = args
        .next()
        .ok_or_else(|| anyhow::anyhow!("usage: conformance-tool <image> <invocation.json>"))?;
    let invocation_path = args
        .next()
        .ok_or_else(|| anyhow::anyhow!("usage: conformance-tool <image> <invocation.json>"))?;
    let invocation_raw = std::fs::read_to_string(&invocation_path)?;
    let invocation: serde_json::Value = serde_json::from_str(&invocation_raw)?;

    let req = ToolRunRequest {
        image,
        invocation,
        token: std::env::var("KUBECLAW_CONFORMANCE_TOKEN").ok(),
        timeout: Duration::from_secs(30),
    };

    match run_tool(&req).await? {
        ToolOutcome::Conformant(v) => {
            println!("CONFORMANT: {v}");
            Ok(())
        }
        other => {
            eprintln!("NOT CONFORMANT: {other:?}");
            std::process::exit(1);
        }
    }
}

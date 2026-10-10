//! CLI entry point: point a real coordinator address at an adapter under
//! test, run this binary, read PASS/FAIL lines. This is what later work
//! (the registry's conformance step, spec §11/§12) shells out to for every
//! newly registered channel adapter.

use std::net::SocketAddr;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let bind: SocketAddr = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "127.0.0.1:9000".to_string())
        .parse()?;

    eprintln!("kubeclaw-conformance-channel: fake coordinator listening on {bind}");
    eprintln!("point the adapter under test's KUBECLAW_COORDINATOR_ADDR at http://{bind}");

    let report = kubeclaw_conformance_channel::run_channel_suite(bind).await?;

    for check in &report.passed {
        println!("PASS {check}");
    }
    for finding in &report.failed {
        println!("FAIL {} — {}", finding.check, finding.detail);
    }

    for w in &report.warnings {
        println!("WARN {} — {}", w.check, w.detail);
    }

    if report.failed.is_empty() {
        Ok(())
    } else {
        std::process::exit(1);
    }
}

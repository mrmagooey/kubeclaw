//! CLI entry point: point a real coordinator address at an adapter under
//! test, run this binary, read PASS/FAIL/UNDECIDED lines. This is what later work
//! (the registry's conformance step, spec §11/§12) shells out to for every
//! newly registered channel adapter.
//!
//! Usage: `kubeclaw-conformance-channel [BIND_ADDR] [--scheme <none|adapter_attested|oidc_jwt|signed_webhook|matrix_event>]`
//! (default `127.0.0.1:9000`, scheme `none`). Exit code: 0 all checks passed, 1 a check failed,
//! 2 nothing failed but a check could not be decided.

use std::net::SocketAddr;

use kubeclaw_conformance_channel::{run_channel_suite_interactive, Scheme, TriggerStep};

const USAGE: &str = "usage: kubeclaw-conformance-channel [BIND_ADDR] [--scheme <none|adapter_attested|oidc_jwt|signed_webhook|matrix_event>]";

fn parse_args(args: impl Iterator<Item = String>) -> Result<(SocketAddr, Scheme), String> {
    let mut bind = None;
    let mut scheme = Scheme::None;
    let mut args = args;
    while let Some(a) = args.next() {
        if a == "--scheme" {
            let v = args.next().ok_or("--scheme needs a value")?;
            scheme = v.parse()?;
        } else if let Some(v) = a.strip_prefix("--scheme=") {
            scheme = v.parse()?;
        } else if a == "--help" || a == "-h" {
            return Err(USAGE.to_string());
        } else if a.starts_with('-') || bind.is_some() {
            return Err(format!("unexpected argument {a:?}\n{USAGE}"));
        } else {
            bind = Some(
                a.parse::<SocketAddr>()
                    .map_err(|e| format!("bad bind address {a:?}: {e}"))?,
            );
        }
    }
    let bind = bind.unwrap_or_else(|| "127.0.0.1:9000".parse().expect("static address"));
    Ok((bind, scheme))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let (bind, scheme) = match parse_args(std::env::args().skip(1)) {
        Ok(v) => v,
        Err(msg) => {
            eprintln!("{msg}");
            std::process::exit(64);
        }
    };

    eprintln!(
        "kubeclaw-conformance-channel: fake coordinator listening on {bind} (scheme {})",
        scheme.as_str()
    );
    eprintln!("point the adapter under test's KUBECLAW_COORDINATOR_ADDR at http://{bind}");

    let listener = tokio::net::TcpListener::bind(bind).await?;
    // The CLI cannot drive your adapter: it tells you what to do and waits for it to happen.
    let report = run_channel_suite_interactive(listener, scheme, |step| async move {
        match step {
            TriggerStep::FirstMessage => eprintln!(
                "ACTION: send a message through your adapter now (it is cut off on purpose; your adapter must reconnect and resend it with the same idempotency_key)"
            ),
            TriggerStep::ResendForcedDrop => eprintln!(
                "ACTION: the first message was not resent after the reconnect; resend it now with the SAME idempotency_key"
            ),
            TriggerStep::SecondMessage => {
                eprintln!("ACTION: send a second, different message through your adapter")
            }
            TriggerStep::Oversize { min_bytes } => eprintln!(
                "NOTE: max_message_bytes_respected needs a message of at least {min_bytes} bytes offered to your adapter; the CLI cannot do that, so the check stays undecided"
            ),
        }
        false
    })
    .await?;

    for check in &report.passed {
        println!("PASS {check}");
    }
    for finding in &report.failed {
        println!("FAIL {} — {}", finding.check, finding.detail);
    }
    for u in &report.undecided {
        println!("UNDECIDED {} — {}", u.check, u.detail);
    }
    for w in &report.warnings {
        println!("WARN {} — {}", w.check, w.detail);
    }

    if !report.failed.is_empty() {
        std::process::exit(1);
    }
    if !report.undecided.is_empty() {
        std::process::exit(2);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(a: &[&str]) -> Result<(SocketAddr, Scheme), String> {
        parse_args(a.iter().map(|s| s.to_string()))
    }

    #[test]
    fn defaults_and_the_scheme_flag_parse() {
        assert_eq!(
            p(&[]).unwrap(),
            ("127.0.0.1:9000".parse().unwrap(), Scheme::None)
        );
        assert_eq!(
            p(&["0.0.0.0:9100", "--scheme", "oidc_jwt"]).unwrap(),
            ("0.0.0.0:9100".parse().unwrap(), Scheme::OidcJwt)
        );
        assert_eq!(
            p(&["--scheme=matrix_event"]).unwrap().1,
            Scheme::MatrixEvent
        );
        assert!(p(&["--scheme", "bogus"]).is_err());
        assert!(p(&["--scheme"]).is_err());
        assert!(p(&["--nope"]).is_err());
    }
}

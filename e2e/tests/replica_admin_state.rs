// e2e/tests/replica_admin_state.rs
//
// Coordinator HA R5 (docs/specs/2026-12-11-v2-coordinator-ha.md): admin sessions are database rows, so with TWO active coordinator
// replicas a login through one pod works on the other, and a logout through the other revokes the token on BOTH. The outcome is the
// assertion; the forced-race proofs are the coordinator integration tests.
//
// The test switches the Deployment to two active replicas itself (`support::replicas::ensure_active_replicas`) and restores single
// mode when it ends, or runs as is on a profile made with `KUBECLAW_E2E_COORDINATOR_REPLICAS=2 ./cluster-up.sh`. The admin listener
// (9002) of each pod is forwarded separately (the Service would pick either replica). It does not touch the existing login and admin
// suites.
//
// COMPILE ONLY from an implementer's session -- the coordinator session runs it. Needs a coordinator image with the R5 admin state
// (a `cluster-refresh.sh` after building the images).
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` and `--test-threads=1`, like every suite in this directory.
mod support;

use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use support::replicas::{ensure_active_replicas, port_forward_to_pod};
use support::*;

const ADMIN: &str = "replica-admin-state";
const ADMIN_PW: &str = "replica-admin-state-password-1";
/// The login limiter's per-address backoff is shared by every test file on a cluster; a throttled login is retried this long.
const THROTTLE_BUDGET: Duration = Duration::from_secs(90);

fn base(pf: &PortForward) -> String {
    format!("http://127.0.0.1:{}", pf.local_port)
}

fn client() -> Result<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .context("building the HTTP client")
}

/// `POST /v1/session` through `base`, waiting out the login throttle (429); any other failure is returned at once.
fn login(http: &reqwest::blocking::Client, base: &str) -> Result<String> {
    let deadline = Instant::now() + THROTTLE_BUDGET;
    loop {
        let resp = http
            .post(format!("{base}/v1/session"))
            .json(&serde_json::json!({"type": "local", "username": ADMIN, "password": ADMIN_PW}))
            .send()
            .context("POST /v1/session")?;
        let status = resp.status().as_u16();
        let body = resp.text().unwrap_or_default();
        if status == 200 {
            let v: serde_json::Value = serde_json::from_str(&body)
                .with_context(|| format!("login body was not JSON: {body}"))?;
            return match v["token"].as_str() {
                Some(t) => Ok(t.to_string()),
                None => bail!("login answered 200 without a token: {body}"),
            };
        }
        if status != 429 || Instant::now() >= deadline {
            bail!("login through {base} answered {status}: {body}");
        }
        std::thread::sleep(Duration::from_secs(3));
    }
}

fn status_of(
    http: &reqwest::blocking::Client,
    base: &str,
    method: reqwest::Method,
    token: &str,
) -> Result<u16> {
    Ok(http
        .request(method, format!("{base}/v1/session"))
        .bearer_auth(token)
        .send()
        .context("session request")?
        .status()
        .as_u16())
}

#[test]
fn a_login_on_one_pod_works_on_the_other_and_a_logout_revokes_on_both() -> Result<()> {
    ensure_control_plane()?;
    // Declared first, so it is dropped last: single mode is restored after everything else is torn down.
    let replicas = ensure_active_replicas(2)?;
    assert_eq!(replicas.pods.len(), 2, "two coordinator pods expected");
    let pg_pf = PortForward::start("postgres", 5432)?;
    seed_local_admin_if_missing(&pg_url_host(pg_pf.local_port), ADMIN, ADMIN_PW)?;
    let pf0 = port_forward_to_pod(&replicas.pods[0], 9002)?;
    let pf1 = port_forward_to_pod(&replicas.pods[1], 9002)?;
    let (b0, b1) = (base(&pf0), base(&pf1));
    let http = client()?;

    let token = login(&http, &b0)?;
    assert_eq!(
        status_of(&http, &b1, reqwest::Method::GET, &token)?,
        200,
        "a session issued through pod 0 must be valid through pod 1"
    );
    assert_eq!(
        status_of(&http, &b1, reqwest::Method::DELETE, &token)?,
        204,
        "logout through pod 1"
    );
    assert_eq!(
        status_of(&http, &b1, reqwest::Method::GET, &token)?,
        401,
        "revoked on the pod that logged out"
    );
    assert_eq!(
        status_of(&http, &b0, reqwest::Method::GET, &token)?,
        401,
        "revoked on the pod that issued it"
    );
    Ok(())
}

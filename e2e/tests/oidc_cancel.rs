// e2e/tests/oidc_cancel.rs
//
// S3.4 (#60): a CANCEL on an oidc_jwt channel is honoured after full verification and is
// owner-scoped. Drives the real Dex login, the reference channel-web `POST /cancel`, the
// coordinator's verify_inbound + cancel_for_owner, and a real slow tool Job.
//
// The stranger-cancel case (a second verified oidc user) cannot be run here: Dex runs
// `mockCallback`, one fixed identity. It is covered at integration level (S3.3, two signed
// tokens). This file covers the owner's cancel plus the unauthenticated and forged-token refusals.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` (dex, channel-web, capability-echo,
// `tool-slow:e2e`, `kubeclaw-channel-web:e2e`, `kubeclaw-coordinator:e2e` rebuilt) and
// `--test-threads=1`.
mod support;

use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Context, Result};
use kubeclaw_broker::KeyRing;
use support::*;

const CAPABILITY_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";
const SLOW_IMAGE: &str = "tool-slow:e2e";
/// Long enough to cancel mid-tool, short enough to finish if the cancel were (wrongly) ignored.
const LONG_TOOL: &str = "CALL_TOOL:slow:{\"seconds\":40,\"echo\":\"oidc-cancel\"}";

fn broker_and_coordinator() -> &'static KeyRing {
    static KEYRING: OnceLock<KeyRing> = OnceLock::new();
    KEYRING.get_or_init(|| {
        adopt_or_bring_up().map(|(ring, _)| ring)
            .expect("bring up the shared signing key, broker and coordinator")
    })
}

/// Best-effort cleanup on Drop (fires on assertion panics too).
struct Cleanup {
    conv: String,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = psql_scalar(&format!(
            "DELETE FROM conversation WHERE conversation_ref = '{}'",
            self.conv
        ));
        let _ = psql_scalar("DELETE FROM role WHERE name LIKE 'e2e-claims-grant-%'");
        let _ = psql_scalar(&format!(
            "DELETE FROM \"user\" WHERE username LIKE 'oidc:{DEX_ISSUER}:%'"
        ));
    }
}

/// Seeds the oidc web channel with the slow tool registered (foreground), then logs in.
fn web_session(conv: &str) -> Result<OidcWebSession> {
    // A crashed earlier run may have left the Dex user as a disabled tombstone.
    let _ = psql_scalar(&format!(
        "DELETE FROM \"user\" WHERE username LIKE 'oidc:{DEX_ISSUER}:%' AND status = 'disabled'"
    ));
    psql_scalar(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features, allowed_entries) \
         VALUES ('web', 'registry.example/kubeclaw-channel-web@sha256:1111111111111111111111111111111111111111111111111111111111111111', 'brokered', 'oidc_jwt', '{}'::jsonb, ARRAY['oidc-token']) \
         ON CONFLICT (type) DO UPDATE SET verification = 'oidc_jwt', allowed_entries = ARRAY['oidc-token']",
    )?;
    let cred = seed_e2e_fixture_with_capability_and_type(
        "web-e2e",
        "web",
        "web-native-unused",
        &["tool:slow"],
        &[("echo", CAPABILITY_ENDPOINT, &[])],
        &["--register-tool", &format!("slow:{SLOW_IMAGE}:")],
    )?;
    psql_scalar("UPDATE channel_manifest SET verification = 'oidc_jwt' WHERE type = 'web'")?;
    start_oidc_web_session(&cred, conv)
}

fn wait_for_new_job(baseline: &[String], budget: Duration) -> Result<String> {
    wait_until(
        "a new tool-slow Job appearing (the turn never reached its tool)",
        budget,
        Duration::from_millis(500),
        || {
            for n in job_names()?.into_iter().filter(|n| !baseline.contains(n)) {
                // Only the slow tool's Job counts: a stray Job must not trigger the cancel early.
                if job_image(&n).is_ok_and(|i| i == SLOW_IMAGE) {
                    return Ok(Some(n));
                }
            }
            Ok(None)
        },
        || format!("baseline {baseline:?}"),
    )
}

/// Joins the background turn thread on drop (client timeout bounds it at 90 s), so Cleanup never
/// deletes rows from under a still-running turn, including on an early `?` exit or a panic.
struct TurnGuard(Option<std::thread::JoinHandle<Result<String>>>);

impl TurnGuard {
    fn join(&mut self) -> Result<String> {
        self.0
            .take()
            .expect("turn already joined")
            .join()
            .map_err(|_| anyhow::anyhow!("the turn thread panicked"))?
    }
}

impl Drop for TurnGuard {
    fn drop(&mut self) {
        if let Some(h) = self.0.take() {
            let _ = h.join();
        }
    }
}

#[test]
fn an_oidc_turn_cancelled_through_channel_web_ends_turn_cancelled() -> Result<()> {
    support::ensure_control_plane()?;
    let _ring = broker_and_coordinator();
    let pid = std::process::id();
    let conv = format!("conv-oidc-cancel-{pid}");
    let _cleanup = Cleanup { conv: conv.clone() };
    let session = web_session(&conv)?;
    // Provisions the oidc principal (JIT) and makes it the conversation's owner.
    session.say("hello", &format!("oc-warm-{pid}"))?;
    let (principal_id, _name) = find_oidc_provisioned_user()?;
    grant_resources_to_oidc_principal(&principal_id, &["tool:slow"])?;

    let before = job_names()?;
    let (client, base, tok, c2) = (
        session.client.clone(),
        session.web_base.clone(),
        session.id_token.clone(),
        conv.clone(),
    );
    let mut turn = TurnGuard(Some(std::thread::spawn(move || -> Result<String> {
        final_text(post_message(
            &client,
            &base,
            &tok,
            &c2,
            LONG_TOOL,
            &format!("oc-long-{pid}"),
        )?)
    })));
    // The turn is now blocked inside its tool, so channel-web has already bound it to its waiter
    // (FIFO pairing is therefore unambiguous when the cancel registers its own waiter next).
    let _job = wait_for_new_job(&before, Duration::from_secs(90))?;
    // Dex's mock asserts one fixed identity, so a re-login is the same principal (the owner); a fresh token
    // keeps this late call clear of the first token's expiry. The in-flight turn already passed verification.
    let cancel_token = session.fresh_token()?;
    let reply: serde_json::Value = session
        .client
        .post(format!("{}/cancel", session.web_base))
        .bearer_auth(&cancel_token)
        .json(&serde_json::json!({"conversation": conv}))
        .timeout(Duration::from_secs(30))
        .send()
        .context("POST /cancel")?
        .json()?;
    assert_eq!(
        reply["cancelled"], true,
        "the owner's oidc cancel is acked: {reply}"
    );
    let text = turn.join()?;
    assert!(
        text.contains("turn_cancelled"),
        "the cancelled turn's stream ends turn_cancelled: {text}"
    );
    // The conversation is usable again.
    let follow = final_text(post_message(
        &session.client,
        &session.web_base,
        &session.fresh_token()?,
        &conv,
        "hello again",
        &format!("oc-follow-{pid}"),
    )?)?;
    assert!(
        follow.contains("echo: hello again"),
        "the follow-up gets the model's echo reply: {follow}"
    );
    Ok(())
}

#[test]
fn a_cancel_with_no_token_is_refused_and_a_forged_token_cannot_cancel() -> Result<()> {
    support::ensure_control_plane()?;
    let _ring = broker_and_coordinator();
    let pid = std::process::id();
    let conv = format!("conv-oidc-cancel2-{pid}");
    let _cleanup = Cleanup { conv: conv.clone() };
    let session = web_session(&conv)?;
    session.say("hello", &format!("oc2-warm-{pid}"))?;
    // No Authorization header: the adapter itself refuses (401) rather than forwarding an empty payload.
    let r = session
        .client
        .post(format!("{}/cancel", session.web_base))
        .json(&serde_json::json!({"conversation": conv}))
        .send()?;
    assert_eq!(r.status(), reqwest::StatusCode::UNAUTHORIZED);
    // A garbage bearer token reaches the coordinator and is refused identity_invalid.
    let bad: serde_json::Value = session
        .client
        .post(format!("{}/cancel", session.web_base))
        .bearer_auth("not-a-jwt")
        .json(&serde_json::json!({"conversation": conv}))
        .send()?
        .json()?;
    assert_eq!(bad["cancelled"], false, "{bad}");
    assert!(
        bad["error"]
            .as_str()
            .unwrap_or_default()
            .contains("identity_invalid"),
        "{bad}"
    );
    Ok(())
}

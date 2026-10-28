// e2e/tests/registration_policy.rs
//
// Registration policy (docs/specs/2026-10-27-v2-registration-policy.md): closed / approval / group / email-domain gate, driven
// through the REAL dex OIDC login, channel-web, the coordinator and the kubeclaw-admin CLI. Requires a cluster from
// `cd e2e && ./cluster-up.sh` and `--test-threads=1`. The cluster is shared across e2e files: a Drop guard restores `open` with no
// gate even on failure.
//
// Dex runs `mockCallback`, which asserts ONE fixed identity (kilgore@kilgore.trout, verified, groups ["authors"]); a "never-seen"
// user is produced by deleting that identity's `user` row between phases (as oidc_cancel.rs does).
mod support;

use std::sync::OnceLock;

use anyhow::{Context, Result};
use kubeclaw_broker::KeyRing;
use support::*;

const CAPABILITY_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";
const ADMIN_USER: &str = "e2e-regpolicy-admin";
const ADMIN_PW: &str = "e2e-regpolicy-admin-pw";
const REGISTRATION_RESOURCE: &str = "registration:oidc:http://dex.kubeclaw-e2e.svc.cluster.local:5556";

fn broker_and_coordinator() -> &'static KeyRing {
    static KEYRING: OnceLock<KeyRing> = OnceLock::new();
    KEYRING.get_or_init(|| {
        adopt_or_bring_up()
            .map(|(ring, _)| ring)
            .expect("bring up the shared signing key, broker and coordinator")
    })
}

struct Web {
    client: reqwest::blocking::Client,
    dex_base: String,
    web_base: String,
    dex_local_port: u16,
    _dex_pf: PortForward,
    _web_pf: PortForward,
}

/// The identity.rs web-fixture setup block, once per process.
fn web_fixture() -> Result<&'static Web> {
    static WEB: OnceLock<std::result::Result<Web, String>> = OnceLock::new();
    WEB.get_or_init(|| build_web().map_err(|e| format!("{e:#}")))
        .as_ref()
        .map_err(|e| anyhow::anyhow!("web fixture setup failed: {e}"))
}

fn build_web() -> Result<Web> {
    psql_scalar(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features, allowed_entries) \
         VALUES ('web', 'registry.example/kubeclaw-channel-web@sha256:1111111111111111111111111111111111111111111111111111111111111111', 'brokered', 'oidc_jwt', '{}'::jsonb, ARRAY['oidc-token']) \
         ON CONFLICT (type) DO UPDATE SET verification = 'oidc_jwt', allowed_entries = ARRAY['oidc-token']",
    )?;
    let channel_credential = seed_e2e_fixture_web_channel(
        "web-e2e",
        "web-native-unused",
        &[("echo", CAPABILITY_ENDPOINT, &[])],
    )?;
    psql_scalar("UPDATE channel_manifest SET verification = 'oidc_jwt' WHERE type = 'web'")?;
    let minted = mint_channel_token_via_cli(
        "e2e-oidc-web-admin",
        "oidc-web-admin-pw-e2e",
        "web",
        "oidc-token",
        "channel-web",
    )
    .context("minting channel-web's token via channel-token mint")?;
    create_binary_secret_multi(
        "channel-web-credentials",
        &[
            ("credential", channel_credential.as_bytes()),
            ("token", minted.token.as_bytes()),
        ],
    )?;
    kubectl(&["-n", NAMESPACE, "rollout", "restart", "deployment/channel-web"])
        .context("restarting channel-web after seeding its credentials Secret")?;
    kubectl(&["-n", NAMESPACE, "rollout", "status", "deployment/channel-web", "--timeout=120s"])
        .context("channel-web never became ready after its credentials Secret was seeded")?;
    wait_for_ready("dex")?;
    wait_for_ready("capability-echo")?;
    let dex_pf = PortForward::start("dex", 5556)?;
    let web_pf = PortForward::start("channel-web", 8080)?;
    let dex_local_port = dex_pf.local_port;
    Ok(Web {
        client: reqwest::blocking::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(90))
            .build()?,
        dex_base: format!("http://127.0.0.1:{dex_local_port}"),
        web_base: format!("http://127.0.0.1:{}", web_pf.local_port),
        dex_local_port,
        _dex_pf: dex_pf,
        _web_pf: web_pf,
    })
}

/// Removes the Dex user and everything that references it. Errors propagate: a silently surviving row would make a
/// "never-seen" phase vacuous.
fn delete_dex_users() -> Result<()> {
    let like = format!("oidc:{DEX_ISSUER}:%");
    let ids = format!("SELECT id FROM \"user\" WHERE username LIKE '{like}'");
    psql_scalar(&format!("DELETE FROM conversation WHERE owner_principal IN ({ids})"))?;
    psql_scalar(&format!("DELETE FROM authz_audit WHERE principal IN ({ids})"))?;
    psql_scalar(&format!("DELETE FROM \"user\" WHERE username LIKE '{like}'"))?;
    Ok(())
}

/// Restores the install to open registration with no gate and removes the Dex user on Drop (assertion panics included).
struct RestoreOpen;
impl Drop for RestoreOpen {
    fn drop(&mut self) {
        // The registration audit rows are kept on purpose: the coordinator's in-memory limiter (60 s per code|subject|via) would
        // otherwise suppress the rows of a back-to-back re-run; the next run waits out the window instead.
        if let Err(e) = psql_scalar("UPDATE registration_policy SET mode = 'open', allowed_groups = '{}', allowed_email_domains = '{}', pending_max = 1000 WHERE id = 1") {
            eprintln!("RestoreOpen: failed to restore open registration: {e:#}");
        }
        if let Err(e) = delete_dex_users() {
            eprintln!("RestoreOpen: failed to delete the Dex users: {e:#}");
        }
    }
}

/// Waits out the coordinator's 60 s audit limiter window since the last registration audit row, then clears those rows.
fn clear_stale_registration_audit() -> Result<()> {
    let age = psql_scalar(&format!(
        "SELECT COALESCE(floor(extract(epoch FROM now() - max(created_at)))::text, 'none') FROM authz_audit WHERE resource LIKE '{REGISTRATION_RESOURCE}%'"
    ))?;
    if let Ok(age) = age.trim().parse::<u64>() {
        if age < 61 {
            let wait = 61 - age;
            eprintln!("registration_policy: last registration audit row is {age}s old; waiting {wait}s for the limiter window");
            std::thread::sleep(std::time::Duration::from_secs(wait));
        }
    }
    psql_scalar(&format!("DELETE FROM authz_audit WHERE resource LIKE '{REGISTRATION_RESOURCE}%'"))?;
    Ok(())
}

fn dex_user_count() -> Result<i64> {
    psql_scalar(&format!("SELECT count(*) FROM \"user\" WHERE username LIKE 'oidc:{DEX_ISSUER}:%'"))?
        .trim()
        .parse()
        .context("count is a number")
}

fn forget_the_dex_user() -> Result<()> {
    delete_dex_users()?;
    anyhow::ensure!(dex_user_count()? == 0, "the Dex user must be gone before a never-seen phase");
    Ok(())
}

/// Sends one message as the Dex identity through channel-web and returns the terminal SSE event text.
fn turn_text(fx: &Web, conv: &str, key: &str) -> Result<String> {
    let token = login_via_dex(&fx.client, &fx.dex_base, &fx.web_base, conv).context("dex login")?;
    let resp = post_message(&fx.client, &fx.web_base, &token, conv, "hello", key)?;
    anyhow::ensure!(resp.status().is_success(), "channel-web returned {}", resp.status());
    let body = resp.text()?;
    let events = parse_sse_events(&body);
    let done = events.last().with_context(|| format!("no SSE events: {body}"))?;
    // No default: a done event without a string `text` is a harness failure, not a vacuously "admitted" empty reply.
    // channel-http puts turn errors in the done event's `text` as `Error { code: "turn_error", message: .. }`; there is no `error` field.
    done["text"]
        .as_str()
        .map(str::to_string)
        .with_context(|| format!("terminal SSE event has no string `text`: {done:?}"))
}

/// The positive form of "admitted": a non-empty reply that is not an error rendering, AND the database agrees.
fn assert_admitted(text: &str) -> Result<()> {
    anyhow::ensure!(!text.trim().is_empty(), "an admitted turn has a non-empty reply");
    for bad in ["identity_invalid", "identity_unavailable", "turn_error", "Error"] {
        anyhow::ensure!(!text.contains(bad), "expected a real reply but got an error rendering ({bad}): {text}");
    }
    let status = psql_scalar(&format!("SELECT status FROM \"user\" WHERE username LIKE 'oidc:{DEX_ISSUER}:%'"))?;
    let convs = psql_scalar(&format!(
        "SELECT count(*) FROM conversation c JOIN \"user\" u ON u.id = c.owner_principal WHERE u.username LIKE 'oidc:{DEX_ISSUER}:%'"
    ))?;
    anyhow::ensure!(status.trim() == "active", "the Dex user must be active, got {status:?}");
    anyhow::ensure!(convs.trim().parse::<i64>()? >= 1, "a conversation owned by the Dex user must exist");
    Ok(())
}

fn audit_reasons(admin: &AdminSession) -> Result<Vec<String>> {
    let rows = admin.json(&["audit", "authz", "--resource", REGISTRATION_RESOURCE])?;
    Ok(rows
        .as_array()
        .context("audit list is an array")?
        .iter()
        .filter_map(|r| r["reason"].as_str().map(str::to_string))
        .collect())
}

fn set_policy(admin: &AdminSession, args: &[&str]) -> Result<()> {
    let mut a = vec!["registration", "set"];
    a.extend_from_slice(args);
    admin.json(&a).map(|_| ())
}

fn pending_usernames(admin: &AdminSession) -> Result<Vec<String>> {
    let pending = admin.json(&["users", "list", "--status", "pending"])?;
    Ok(pending
        .as_array()
        .context("users list is an array")?
        .iter()
        .filter_map(|u| u["username"].as_str().map(str::to_string))
        .collect())
}

#[test]
fn closed_approval_and_group_gate_drive_real_dex_sign_ins() -> Result<()> {
    let _ring = broker_and_coordinator();
    ensure_control_plane()?;
    let restore = RestoreOpen; // armed BEFORE the first policy change
    let fx = web_fixture()?;
    let admin = admin_session(ADMIN_USER, ADMIN_PW)?;
    // Stale rows from an earlier crashed run would make the audit assertions pass vacuously.
    clear_stale_registration_audit()?;
    set_policy(&admin, &["--mode", "open"])?;
    forget_the_dex_user()?;

    // Phase 0 (control): open provisions and the turn completes. Proves the fixture and the count query below.
    let text = turn_text(fx, "conv-reg-0", "reg-0")?;
    assert_admitted(&text).context("control: open registration admits the Dex user")?;
    assert_eq!(dex_user_count()?, 1, "control: the count query sees a provisioned user");

    // Phase 1: closed. The EXISTING user still works; a never-seen one is refused identity_invalid, audited, and no row is written.
    set_policy(&admin, &["--mode", "closed"])?;
    let text = turn_text(fx, "conv-reg-1", "reg-1")?;
    assert_admitted(&text).context("an existing user is not re-evaluated under closed")?;
    forget_the_dex_user()?;
    let text = turn_text(fx, "conv-reg-1b", "reg-1b")?;
    assert!(text.contains("identity_invalid"), "closed refuses a never-seen subject: {text}");
    assert!(
        !text.to_lowercase().contains("closed") && !text.to_lowercase().contains("registration"),
        "the wire must not reveal why: {text}"
    );
    assert_eq!(dex_user_count()?, 0, "closed wrote no user row");
    let reasons = audit_reasons(&admin)?;
    assert!(
        reasons.iter().any(|r| r.starts_with("registration_closed;user=oidc:")),
        "audit shows registration_closed: {reasons:?}"
    );
    // Admin OIDC login is gated by the same policy and audited with via=admin_login.
    let dex_client = reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let admin_id_token = dex_id_token(
        &dex_client,
        &format!("http://127.0.0.1:{}", fx.dex_local_port),
        ADMIN_OIDC_CLIENT_ID,
        ADMIN_OIDC_CLIENT_SECRET,
        ADMIN_OIDC_REDIRECT_URI,
    )?;
    let login_status = reqwest::blocking::Client::new()
        .post(format!("{}/authenticate", admin.addr))
        .json(&serde_json::json!({"type": "oidc", "id_token": admin_id_token}))
        .send()?
        .status();
    assert_eq!(
        login_status,
        reqwest::StatusCode::UNAUTHORIZED,
        "closed refuses a never-seen admin OIDC login with the generic 401"
    );
    let via = psql_scalar(&format!(
        "SELECT via FROM authz_audit WHERE resource = '{REGISTRATION_RESOURCE}' AND via = 'admin_login' AND reason LIKE 'registration_closed%' LIMIT 1"
    ))?;
    assert_eq!(via.trim(), "admin_login");
    assert_eq!(dex_user_count()?, 0);

    // Phase 2: approval. Held pending, visible to the admin, still refused, then approved and admitted.
    set_policy(&admin, &["--mode", "approval"])?;
    let text = turn_text(fx, "conv-reg-2", "reg-2")?;
    assert!(text.contains("identity_invalid"), "a pending user is refused: {text}");
    let held = pending_usernames(&admin)?;
    assert_eq!(held.len(), 1, "exactly the Dex user is pending: {held:?}");
    assert!(held[0].starts_with(&format!("oidc:{DEX_ISSUER}:")));
    let reasons = audit_reasons(&admin)?;
    assert!(reasons.iter().any(|r| r.starts_with("registration_pending;")), "{reasons:?}");
    let again = turn_text(fx, "conv-reg-2b", "reg-2b")?;
    assert!(again.contains("identity_invalid"), "still pending, still refused: {again}");
    let reasons = audit_reasons(&admin)?;
    assert!(reasons.iter().any(|r| r.starts_with("user_pending;")), "{reasons:?}");
    admin.json(&["users", "approve", &held[0]])?;
    let text = turn_text(fx, "conv-reg-2c", "reg-2c")?;
    assert_admitted(&text).context("the next turn after approval succeeds")?;
    assert!(pending_usernames(&admin)?.is_empty(), "approval leaves nothing pending");

    // Phase 3: the group gate. Dex asserts groups ["authors"]; a gate on another group refuses (in OPEN mode too), the right one admits.
    forget_the_dex_user()?;
    set_policy(&admin, &["--mode", "open", "--allowed-group", "engineers"])?;
    let text = turn_text(fx, "conv-reg-3", "reg-3")?;
    assert!(text.contains("identity_invalid"), "a user outside the gated group is refused: {text}");
    assert_eq!(dex_user_count()?, 0);
    let reasons = audit_reasons(&admin)?;
    assert!(reasons.iter().any(|r| r.starts_with("group_mismatch;")), "{reasons:?}");
    set_policy(&admin, &["--mode", "open", "--allowed-group", "authors"])?;
    let text = turn_text(fx, "conv-reg-3b", "reg-3b")?;
    assert_admitted(&text).context("the right group is admitted")?;

    // Phase 4: the email-domain gate (dex mock asserts kilgore@kilgore.trout, verified).
    forget_the_dex_user()?;
    set_policy(&admin, &["--mode", "open", "--allowed-email-domain", "corp.example"])?;
    let text = turn_text(fx, "conv-reg-4", "reg-4")?;
    assert!(text.contains("identity_invalid"), "a verified email on another domain is refused: {text}");
    assert_eq!(dex_user_count()?, 0);
    let reasons = audit_reasons(&admin)?;
    assert!(reasons.iter().any(|r| r.starts_with("domain_mismatch;")), "{reasons:?}");
    set_policy(&admin, &["--mode", "open", "--allowed-email-domain", "KILGORE.trout"])?;
    let text = turn_text(fx, "conv-reg-4b", "reg-4b")?;
    assert_admitted(&text).context("the matching domain (case-insensitive) is admitted")?;

    // Teardown restores open; assert it actually did (the Drop guard also runs on failure).
    drop(restore);
    let mode = psql_scalar(
        "SELECT mode || '|' || cardinality(allowed_groups) || '|' || cardinality(allowed_email_domains) FROM registration_policy WHERE id = 1",
    )?;
    assert_eq!(mode.trim(), "open|0|0", "the shared cluster must not be left closed or gated");
    Ok(())
}

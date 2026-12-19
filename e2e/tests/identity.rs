// e2e/tests/identity.rs
//
// M2c Task 8: proves identity (docs/specs/2026-09-15-v2-m2c-identity.md)
// on a REAL cluster, against a REAL OIDC provider -- not a hand-rolled
// fake JWKS endpoint (see e2e/manifests/dex.yaml's header comment for why
// Dex's `mockCallback` connector satisfies "did not come from this
// design"):
//
//   1. a local account authenticating against the admin REST surface
//      (architecture spec §8) -- `kubeclaw-store seed` (the real operator
//      CLI) creates the account, `POST /v1/session` verifies the
//      password, `GET /v1/session`/`GET /admin/users` prove the
//      resulting session is actually authorized, not merely issued.
//   2. an OIDC login through the web adapter (reference/channel-web) into
//      a completed turn, with the coordinator verifying the ID token
//      (crates/coordinator/src/auth/oidc.rs) through the broker's JWKS
//      passthrough, and the resulting principal visible in the
//      conversation via a real capability call (the same style
//      capability.rs already uses to prove a capability token's
//      identity).
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` with
// e2e/manifests/dex.yaml, channel-web.yaml, capability-echo.yaml and the
// oidc-jwks/oidc-token broker-catalog entries (broker.yaml) applied, plus
// the `kubeclaw-channel-web:e2e` and `dexidp/dex:v2.41.1` images present
// in minikube's docker daemon. Must run with `--test-threads=1` (see
// egress.rs's own header reasoning, which applies identically here).
mod support;

use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use kubeclaw_broker::KeyRing;

use support::*;

const CAPABILITY_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";
fn broker_and_coordinator() -> &'static KeyRing {
    static KEYRING: OnceLock<KeyRing> = OnceLock::new();
    KEYRING.get_or_init(|| {
        adopt_or_bring_up().map(|(ring, _)| ring)
            .expect("failed to seed the shared signing key and bring up broker + coordinator")
    })
}

// ---------- test 1: a local account against the admin REST surface ----------

#[test]
fn a_local_account_authenticates_against_the_admin_rest_surface() -> Result<()> {
    let _ring = broker_and_coordinator();
    // Exact login answers below (200 / 401): earlier files' deliberate failures must not have this address backed off.
    forget_loopback_login_failures()?;

    let pg_pf = PortForward::start("postgres", 5432)?;
    let database_url = format!(
        "postgres://kubeclaw:kubeclaw-e2e-password@127.0.0.1:{}/kubeclaw",
        pg_pf.local_port
    );

    // Idempotent re-seed: `--if-missing` leaves a prior run's admin (same fixed
    // password) in place.
    seed_local_admin_if_missing(
        &database_url,
        "e2e-local-admin",
        "correct-horse-battery-staple",
    )
    .context("seeding the local admin account via the real `kubeclaw-store seed` CLI")?;

    let admin_pf = PortForward::start("coordinator", 9002)?;
    let admin_addr = format!("http://127.0.0.1:{}", admin_pf.local_port);
    let client = reqwest::blocking::Client::new();

    // The claim under test: the right local credential authenticates.
    let resp = client
        .post(format!("{admin_addr}/v1/session"))
        .json(&serde_json::json!({
            "type": "local",
            "username": "e2e-local-admin",
            "password": "correct-horse-battery-staple",
        }))
        .send()
        .context("POST /v1/session failed")?;
    assert!(
        resp.status().is_success(),
        "authenticate with the right password must succeed, got {}",
        resp.status()
    );
    let body: serde_json::Value = resp.json().context("parsing /v1/session response")?;
    let token = body["token"]
        .as_str()
        .unwrap_or_else(|| panic!("no 'token' field in /v1/session response: {body:?}"))
        .to_string();

    let whoami = client
        .get(format!("{admin_addr}/v1/session"))
        .bearer_auth(&token)
        .send()
        .context("GET /v1/session failed")?;
    assert!(
        whoami.status().is_success(),
        "whoami returned {}",
        whoami.status()
    );
    let whoami_body: serde_json::Value = whoami.json()?;
    assert_eq!(whoami_body["user"]["username"], "e2e-local-admin");

    // The seeded account's `admin` role granting `admin:*` is what proves
    // this session can actually use the admin surface, not merely that it
    // holds a token: `GET /admin/users` is authorization-gated
    // (`require_admin_grant`), unlike `/v1/session`.
    // The list is keyset-paged (`{items, next_cursor}`) and the shared
    // cluster accumulates users, so follow the cursor rather than reading
    // only the first page.
    let mut usernames: Vec<String> = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..500 {
        let mut url = format!("{admin_addr}/admin/users");
        if let Some(c) = &cursor {
            url.push_str(&format!("?cursor={c}"));
        }
        let users = client
            .get(url)
            .bearer_auth(&token)
            .send()
            .context("GET /admin/users failed")?;
        assert!(
            users.status().is_success(),
            "GET /admin/users returned {} -- the seeded admin's admin:* grant must cover it",
            users.status()
        );
        let users_body: serde_json::Value = users.json()?;
        usernames.extend(
            users_body["items"]
                .as_array()
                .unwrap_or_else(|| panic!("GET /admin/users did not return an items array: {users_body:?}"))
                .iter()
                .filter_map(|u| u["username"].as_str().map(str::to_string)),
        );
        match users_body["next_cursor"].as_str() {
            Some(c) => cursor = Some(c.to_string()),
            None => break,
        }
    }
    assert!(
        usernames.iter().any(|u| u == "e2e-local-admin"),
        "the seeded admin must appear in its own GET /admin/users: {usernames:?}"
    );

    // Positive control #1, in the SAME test: the wrong password must be
    // rejected. Without this, "authenticate succeeded" could just mean
    // the endpoint accepts anything.
    let wrong = client
        .post(format!("{admin_addr}/v1/session"))
        .json(&serde_json::json!({
            "type": "local",
            "username": "e2e-local-admin",
            "password": "definitely-not-the-password",
        }))
        .send()
        .context("POST /v1/session (wrong password) failed")?;
    assert_eq!(
        wrong.status(),
        reqwest::StatusCode::UNAUTHORIZED,
        "a wrong password must be rejected"
    );

    // Positive control #2, in the SAME test: no bearer token must not
    // reach an authenticated endpoint either -- proves `/v1/session` is
    // actually gated, not merely that a valid token happens to also work.
    let no_auth = client
        .get(format!("{admin_addr}/v1/session"))
        .send()
        .context("GET /v1/session (no token) failed")?;
    assert_eq!(
        no_auth.status(),
        reqwest::StatusCode::UNAUTHORIZED,
        "a request with no bearer token must be rejected"
    );

    Ok(())
}

// ---------- test 1b: the kubeclaw-admin CLI against the live cluster ----------
//
// `run_admin_cli` lives in support/mod.rs (M2d Task 7 fix round 1: was
// duplicated here and in matrix.rs; moved to the shared module instead of
// copy-pasted a second time).

/// Drives the `kubeclaw-admin` CLI (rather than raw `reqwest`, as test 1
/// above does) against the live cluster's admin surface: `login
/// --password-stdin` against a freshly seeded local admin, `users` with
/// the resulting token, and a wrong-password login. Uses a different
/// seeded username from test 1 so the two tests cannot interfere with
/// each other even when run in the same suite invocation.
#[test]
fn the_kubeclaw_admin_cli_drives_the_live_admin_rest_surface() -> Result<()> {
    let _ring = broker_and_coordinator();
    // Exact login answers below (200 / 401): earlier files' deliberate failures must not have this address backed off.
    forget_loopback_login_failures()?;

    let pg_pf = PortForward::start("postgres", 5432)?;
    let database_url = format!(
        "postgres://kubeclaw:kubeclaw-e2e-password@127.0.0.1:{}/kubeclaw",
        pg_pf.local_port
    );

    // Same idempotent re-seed as test 1: `--if-missing`, fixed password.
    seed_local_admin_if_missing(
        &database_url,
        "e2e-admin-cli-user",
        "cli-correct-horse-battery",
    )
    .context("seeding the local admin account via the real `kubeclaw-store seed` CLI")?;

    let admin_pf = PortForward::start("coordinator", 9002)?;
    let admin_addr = format!("http://127.0.0.1:{}", admin_pf.local_port);
    let binary = admin_cli_binary()?;

    // The claim under test: `login --password-stdin` with the right
    // password prints a bare token.
    let (ok, stdout, stderr) = run_admin_cli(
        &binary,
        &admin_addr,
        &[
            "login",
            "--username",
            "e2e-admin-cli-user",
            "--password-stdin",
        ],
        Some("cli-correct-horse-battery\n"),
    )?;
    assert!(ok, "login --password-stdin must exit 0, stderr: {stderr}");
    let token = stdout;
    assert!(!token.is_empty(), "login must print a non-empty token");

    // That token actually works: `users` includes the seeded admin (its
    // seeded account carries the admin:* grant, same as test 1).
    let (ok, stdout, stderr) =
        run_admin_cli(&binary, &admin_addr, &["users", "--token", &token], None)?;
    assert!(
        ok,
        "users with a valid granted token must exit 0, stderr: {stderr}"
    );
    assert!(
        stdout.contains("e2e-admin-cli-user"),
        "users output must contain the seeded admin: {stdout}"
    );

    // Positive control, in the SAME test: the wrong password (same
    // username) must be rejected non-zero, so the success above isn't
    // just the CLI accepting anything.
    let (ok, stdout, stderr) = run_admin_cli(
        &binary,
        &admin_addr,
        &[
            "login",
            "--username",
            "e2e-admin-cli-user",
            "--password",
            "definitely-wrong",
        ],
        None,
    )?;
    assert!(!ok, "login with a wrong password must exit non-zero");
    assert!(
        stdout.is_empty(),
        "stdout must be empty on a failed login: {stdout}"
    );
    assert_eq!(stderr, "authentication failed");

    Ok(())
}

/// Deletes any e2e-fixture role this test previously bound to `user_id`
/// (matched by name prefix, same idiom `seed-e2e-fixture`'s own comment
/// documents for idempotent re-seeding) and grants `capability:echo` to it,
/// bound to both the user and the `web-e2e` channel's ceiling -- the same
/// intersection `SqlPolicyEngine::authorize` requires that
/// `grant_resource` (crates/coordinator/src/bin/kubeclaw-coordinator.rs)
/// establishes for a `seed-e2e-fixture`-created native principal. Written
/// directly in SQL here because the OIDC principal being granted does not
/// exist until *after* its first (JIT-provisioning) login, so
/// `seed-e2e-fixture`'s own `--grant` (which only ever grants to a
/// principal IT just created) cannot reach it.
fn grant_capability_to_oidc_principal(user_id: &str) -> Result<()> {
    psql_scalar(&format!(
        "DELETE FROM role WHERE name LIKE 'e2e-oidc-grant-%' \
           AND id IN (SELECT role_id FROM role_binding WHERE subject_kind = 'user' AND subject_id = '{user_id}')"
    ))?;
    psql_scalar(&format!(
        "WITH r AS ( \
             INSERT INTO role (name) VALUES ('e2e-oidc-grant-' || gen_random_uuid()) RETURNING id \
         ), rp AS ( \
             INSERT INTO role_permission (role_id, verb, resource) \
             SELECT id, 'invoke', 'capability:echo' FROM r RETURNING role_id \
         ), rb1 AS ( \
             INSERT INTO role_binding (role_id, subject_kind, subject_id) \
             SELECT id, 'user', '{user_id}' FROM r RETURNING role_id \
         ) \
         INSERT INTO role_binding (role_id, subject_kind, subject_id) \
         SELECT id, 'channel_instance', 'web-e2e' FROM r"
    ))?;
    Ok(())
}

// ---------- #12: admin OIDC login uses its own audience ----------

#[test]
fn admin_oidc_login_accepts_only_the_admin_audience() -> Result<()> {
    let _ring = broker_and_coordinator();
    // Exact login answers below (200 / 401): earlier files' deliberate failures must not have this address backed off.
    forget_loopback_login_failures()?;
    wait_for_ready("dex")?;

    let dex_pf = PortForward::start("dex", 5556)?;
    let dex_base = format!("http://127.0.0.1:{}", dex_pf.local_port);
    let admin_pf = PortForward::start("coordinator", 9002)?;
    let admin_addr = format!("http://127.0.0.1:{}", admin_pf.local_port);
    let dex_client = reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let client = reqwest::blocking::Client::new();

    let admin_token = dex_id_token(
        &dex_client,
        &dex_base,
        ADMIN_OIDC_CLIENT_ID,
        ADMIN_OIDC_CLIENT_SECRET,
        ADMIN_OIDC_REDIRECT_URI,
    )
    .context("minting an admin-audience ID token from Dex")?;
    let channel_token = dex_id_token(
        &dex_client,
        &dex_base,
        OIDC_CLIENT_ID,
        WEB_OIDC_CLIENT_SECRET,
        WEB_OIDC_REDIRECT_URI,
    )
    .context("minting a channel-audience ID token from Dex")?;

    let login = |id_token: &str| -> Result<reqwest::blocking::Response> {
        client
            .post(format!("{admin_addr}/v1/session"))
            .json(&serde_json::json!({"type": "oidc", "id_token": id_token}))
            .send()
            .context("POST /v1/session failed")
    };

    // Positive control: the admin audience logs in and gets a session token.
    let ok = login(&admin_token)?;
    assert!(
        ok.status().is_success(),
        "an admin-audience ID token must log in, got {}",
        ok.status()
    );
    let body: serde_json::Value = ok.json()?;
    assert!(body["token"].is_string(), "no session token: {body:?}");

    // The bug under test: a channel-audience token is not an admin login.
    let refused = login(&channel_token)?;
    assert_eq!(
        refused.status(),
        reqwest::StatusCode::UNAUTHORIZED,
        "a channel-audience ID token must be refused at admin login"
    );
    Ok(())
}

// ---------- test 2: an OIDC login through the web adapter into a completed turn ----------

#[test]
fn an_oidc_login_through_the_web_adapter_completes_a_verified_turn() -> Result<()> {
    let _ring = broker_and_coordinator();

    // The `web` channel_manifest row -- `verification: oidc_jwt` is what
    // makes the coordinator apply OIDC verification to this instance's
    // turns at all (channel/mod.rs's dispatch on `Verification::OidcJwt`).
    // Forced unconditionally regardless of insert order against
    // `seed_e2e_fixture_web_channel`'s own `ON CONFLICT (type) DO NOTHING`
    // insert below.
    //
    // Raw SQL, not `kubeclaw-admin registry put channel`: no admin session
    // exists yet at this point in the test (one isn't created until right
    // before the channel-token mint, below) -- and PUT's schema requires a
    // fully populated `features` object, whereas this row has carried a
    // bare `{}` since M2c Task 8 (nothing this suite exercises reads it),
    // so switching here would be a second, untested behaviour change this
    // fix doesn't ask for. Safe against the "never seed into a running
    // coordinator's DB" rule regardless: `channel_manifest` is registry
    // configuration `registry::get_channel` reads fresh per request, not
    // state a periodic health probe flushes or reconciles.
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
    // Belt-and-suspenders: `seed_e2e_fixture_web_channel`'s own insert
    // would leave `verification` at its literal `'none'` on a fresh
    // database where this is the very first row for type 'web' (the
    // upsert above only wins on ON CONFLICT). Force it again so this
    // test's core precondition never depends on statement ordering.
    psql_scalar("UPDATE channel_manifest SET verification = 'oidc_jwt' WHERE type = 'web'")?;

    // The workload token authorizing channel-web to spend the broker's
    // `oidc-token` catalog credential -- minted via `kubeclaw-admin
    // channel-token mint` (piece B, B5/B8), the one route/verb that mints
    // every channel adapter token now, brokered or local alike. Proves
    // `POST /admin/channel-tokens` live for a BROKERED channel (piece A's
    // tunnel.rs already proved it for `local`). `mint_channel_token_via_cli`
    // (support/mod.rs) is the shared flow this and `matrix.rs` both drive.
    let minted = mint_channel_token_via_cli(
        "e2e-oidc-web-admin",
        "oidc-web-admin-pw-e2e",
        "web",
        "oidc-token",
        "channel-web",
    )
    .context("minting channel-web's token via channel-token mint")?;
    let workload_token = minted.token.clone();

    create_binary_secret_multi(
        "channel-web-credentials",
        &[
            ("credential", channel_credential.as_bytes()),
            ("token", workload_token.as_bytes()),
        ],
    )?;

    kubectl(&[
        "-n",
        NAMESPACE,
        "rollout",
        "restart",
        "deployment/channel-web",
    ])
    .context("restarting channel-web after seeding its credentials Secret")?;
    kubectl(&[
        "-n",
        NAMESPACE,
        "rollout",
        "status",
        "deployment/channel-web",
        "--timeout=120s",
    ])
    .context("channel-web never became ready after its credentials Secret was seeded")?;
    wait_for_ready("dex")?;
    wait_for_ready("capability-echo")?;

    let dex_pf = PortForward::start("dex", 5556)?;
    let web_pf = PortForward::start("channel-web", 8080)?;
    let dex_base = format!("http://127.0.0.1:{}", dex_pf.local_port);
    let web_base = format!("http://127.0.0.1:{}", web_pf.local_port);
    let client = reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;

    let id_token = login_via_dex(&client, &dex_base, &web_base, "conv-identity-1")
        .context("driving the OIDC Authorization Code + PKCE flow against the real Dex")?;
    let logged_in_at = std::time::Instant::now();

    // First message: no grants exist for this subject yet, so this is what
    // JIT-provisions the zero-grant `user` row (identity::
    // resolve_or_provision_oidc, called from verify_and_resolve_oidc_principal
    // on every turn for an oidc_jwt-verification channel) -- proving the
    // coordinator really did verify a real Dex-issued token, since that
    // provisioning only happens on the far side of a successful `verify`.
    let jit_resp = post_message(
        &client,
        &web_base,
        &id_token,
        "conv-identity-1",
        "hello",
        "turn-identity-jit",
    )?;
    assert!(
        jit_resp.status().is_success(),
        "a verified-but-zero-grant turn must still complete, not error: {}",
        jit_resp.status()
    );

    let (principal_id, principal_username) = find_oidc_provisioned_user()?;
    assert!(
        principal_username.starts_with(&format!("oidc:{DEX_ISSUER}:")),
        "a JIT-provisioned username must be 'oidc:<issuer>:<subject>': {principal_username}"
    );

    grant_capability_to_oidc_principal(&principal_id)
        .context("granting capability:echo to the JIT-provisioned OIDC principal")?;

    // Second message, same verified identity, now granted: the claim under
    // test -- a real OIDC login, verified by the coordinator, reaches a
    // completed turn with the verified principal visible in it.
    let resp = post_message(
        &client,
        &web_base,
        &id_token,
        "conv-identity-1",
        "CALL_TOOL:echo__echo:{\"text\":\"hi\"}",
        "turn-identity-granted",
    )?;
    assert!(
        resp.status().is_success(),
        "channel-web returned {}",
        resp.status()
    );
    let body = resp.text().context("reading channel-web SSE body")?;
    let events = parse_sse_events(&body);
    let done = events
        .last()
        .unwrap_or_else(|| panic!("no SSE events at all: {body}"));
    let text = done["text"]
        .as_str()
        .unwrap_or_else(|| panic!("no 'text' field in the terminal SSE event: {done:?}"));
    assert!(
        text.contains("hi"),
        "the capability's own output must come back through the turn loop: {done:?}"
    );
    // The capability echoes the principal it VERIFIED from the identity
    // token the coordinator minted for this call -- never anything the
    // model supplied -- so this is a real test of the OIDC-verified
    // principal reaching a completed turn, not a restatement of the OIDC
    // unit tests that already cover `OidcVerifier` in isolation.
    assert!(
        text.contains(&principal_id),
        "the capability must have verified the OIDC-provisioned principal ({principal_id}): {done:?}"
    );

    // Issue #71: the coordinator's default-level log shows the accepted turn's lifecycle (ids only) and never the ID token.
    // Every coordinator pod: on the HA profile the turn ran on whichever replica admitted it.
    let coordinator_log = coordinator_logs_all().context("reading the coordinator logs")?;
    assert!(
        coordinator_log.lines().any(|l| l.contains("turn finished")
            && l.contains("outcome=\"completed\"")
            && l.contains(&format!("principal_id={principal_id}"))
            && l.contains("turn_id=")),
        "no `turn finished` line for the verified principal {principal_id} in the coordinator log"
    );
    assert!(
        coordinator_log.lines().any(|l| l.contains("turn started") && l.contains("turn_id=")),
        "no `turn started` line in the coordinator log"
    );
    assert!(
        !coordinator_log.contains(&id_token),
        "the coordinator log must never contain the ID token"
    );

    // Positive control, in the SAME test: a token that fails verification
    // must reject the turn outright, never downgrade to anonymous (spec
    // §2's binding rule) -- proving the acceptance above is because the
    // coordinator verified a REAL token, not because this channel accepts
    // anything with the right shape. Flipping one base64url character in
    // the signature segment corrupts it while staying syntactically a JWT.
    let mut tampered = id_token.clone();
    let sig_start = tampered.rfind('.').map(|i| i + 1).unwrap_or(0);
    let last = tampered.len() - 1;
    let flipped = if tampered.as_bytes()[last] == b'A' {
        'B'
    } else {
        'A'
    };
    tampered.replace_range(last..=last, &flipped.to_string());
    assert!(
        sig_start < last,
        "sanity: the id_token must have a non-empty signature segment"
    );

    let bad_resp = post_message(
        &client,
        &web_base,
        &tampered,
        "conv-identity-1",
        "CALL_TOOL:echo__echo:{\"text\":\"should-not-run\"}",
        "turn-identity-tampered",
    )?;
    // channel-web's own `/message` never rejects at the HTTP layer for a
    // bad token (it forwards whatever Bearer value it received) -- the
    // rejection happens one hop further in, at the coordinator, and comes
    // back as the turn's own terminal SSE event.
    assert!(
        bad_resp.status().is_success(),
        "channel-web returned {}",
        bad_resp.status()
    );
    let bad_body = bad_resp.text().context("reading tampered-token SSE body")?;
    let bad_events = parse_sse_events(&bad_body);
    let bad_done = bad_events
        .last()
        .unwrap_or_else(|| panic!("no SSE events for the tampered-token call: {bad_body}"));
    let bad_text = bad_done["text"].as_str().unwrap_or_default();
    assert!(
        !bad_text.contains("should-not-run") && !bad_text.contains(&principal_id),
        "a tampered token must never reach the capability or resolve the real principal: {bad_done:?}"
    );
    assert!(
        bad_text.contains("identity_invalid"),
        "a tampered token must be rejected with the typed `identity_invalid` code, never silently \
         downgraded to anonymous: {bad_done:?}"
    );

    // Issue #25: the SAME genuine token, once past `exp` plus the verifier's clock-skew leeway, is refused as
    // `identity_expired` (not `identity_invalid`), so the adapter can ask the user to sign in again. The lifetime is the Dex
    // config's (e2e/manifests/dex.yaml) and the leeway the coordinator's configured KUBECLAW_OIDC_CLOCK_SKEW_SECS, so this
    // follows both instead of hard-coding them; 10 s of margin.
    let dex_yaml = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/manifests/dex.yaml"))?;
    let lifetime = support::parse_dex_lifetime(&dex_yaml).expect("e2e/manifests/dex.yaml sets expiry.idTokens");
    let expired_after = lifetime + support::coordinator_clock_skew()? + Duration::from_secs(10);
    if let Some(remaining) = expired_after.checked_sub(logged_in_at.elapsed()) {
        std::thread::sleep(remaining);
    }
    let expired_resp = post_message(
        &client,
        &web_base,
        &id_token,
        "conv-identity-1",
        "CALL_TOOL:echo__echo:{\"text\":\"should-not-run-expired\"}",
        "turn-identity-expired",
    )?;
    let expired_body = expired_resp
        .text()
        .context("reading expired-token SSE body")?;
    let expired_events = parse_sse_events(&expired_body);
    let expired_done = expired_events
        .last()
        .unwrap_or_else(|| panic!("no SSE events for the expired-token call: {expired_body}"));
    let expired_text = expired_done["text"].as_str().unwrap_or_default();
    let expired_error = expired_done["error"].as_str().unwrap_or_default();
    assert!(
        !expired_text.contains("should-not-run-expired"),
        "an expired token must never reach the capability: {expired_done:?}"
    );
    assert!(
        format!("{expired_text}{expired_error}").contains("identity_expired"),
        "an expired ID token must surface `identity_expired` to the adapter: {expired_done:?}"
    );

    Ok(())
}

// ---------- test 3: an OIDC login's groups claim gates a tool via a group-bound role ----------
//
// D5 (gap-closure, audit finding N4): proves the whole pipeline the M2c
// spec specced but nothing end-to-end exercised until now -- a real,
// Dex-verified `groups` claim, reconciled by the coordinator's own
// `reconcile_groups` (never a hand-inserted grant), actually gates a real
// tool invocation through a group-bound role. Companion product fix:
// `reference/channel-web` used to hardcode `scope=openid`, so no IdP ever
// sent a `groups` claim at all -- see `login_via_dex`'s scope assertion
// above and `KUBECLAW_OIDC_SCOPES` in `e2e/manifests/channel-web.yaml`.
//
// Re-runnability note (see the research this brief cites): Dex's
// `mockCallback` connector always asserts the SAME fixed identity and
// always claims exactly `groups: ["authors"]` -- that identity and that
// group name are shared fixture state across every run on this cluster,
// never pid-suffixed. Only the role/binding/capability names below are.

fn write_json_file(name: &str, body: &serde_json::Value) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!(
        "kubeclaw-e2e-identity-{name}-{}.json",
        std::process::id()
    ));
    std::fs::write(&path, serde_json::to_vec(body).expect("serialise")).expect("write json file");
    path
}

/// Best-effort teardown for the two pid-suffixed role/binding pairs this
/// test creates, on `Drop` so it fires even if an assertion panics
/// partway through (same shape as `group_admin.rs`'s `Cleanup`).
/// Deliberately never touches group `authors` or `negative_group`
/// themselves, nor the JIT-provisioned OIDC user row -- all three are
/// shared fixture state a concurrent run may still depend on, and
/// `authors` membership is self-healing (re-reconciled from the claim on
/// every login) regardless of what this leaves behind.
struct GroupRbacCleanup {
    admin_binary: std::path::PathBuf,
    admin_addr: String,
    token: String,
    role: String,
    negative_role: String,
    negative_group: String,
    files: Vec<std::path::PathBuf>,
}

impl Drop for GroupRbacCleanup {
    fn drop(&mut self) {
        let _ = run_admin_cli(
            &self.admin_binary,
            &self.admin_addr,
            &[
                "binding",
                "delete",
                "--role",
                &self.role,
                "--subject-kind",
                "group",
                "--subject",
                "authors",
                "--token",
                &self.token,
            ],
            None,
        );
        let _ = run_admin_cli(
            &self.admin_binary,
            &self.admin_addr,
            &[
                "binding",
                "delete",
                "--role",
                &self.role,
                "--subject-kind",
                "channel_instance",
                "--subject",
                "web-e2e",
                "--token",
                &self.token,
            ],
            None,
        );
        let _ = run_admin_cli(
            &self.admin_binary,
            &self.admin_addr,
            &["role", "delete", &self.role, "--token", &self.token],
            None,
        );
        let _ = run_admin_cli(
            &self.admin_binary,
            &self.admin_addr,
            &[
                "binding",
                "delete",
                "--role",
                &self.negative_role,
                "--subject-kind",
                "group",
                "--subject",
                &self.negative_group,
                "--token",
                &self.token,
            ],
            None,
        );
        let _ = run_admin_cli(
            &self.admin_binary,
            &self.admin_addr,
            &[
                "binding",
                "delete",
                "--role",
                &self.negative_role,
                "--subject-kind",
                "channel_instance",
                "--subject",
                "web-e2e",
                "--token",
                &self.token,
            ],
            None,
        );
        let _ = run_admin_cli(
            &self.admin_binary,
            &self.admin_addr,
            &[
                "role",
                "delete",
                &self.negative_role,
                "--token",
                &self.token,
            ],
            None,
        );
        for f in &self.files {
            let _ = std::fs::remove_file(f);
        }
    }
}

#[test]
fn an_oidc_logins_groups_claim_gates_a_tool_via_a_group_bound_role() -> Result<()> {
    let _ring = broker_and_coordinator();
    let pid = std::process::id();

    psql_scalar(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features, allowed_entries) \
         VALUES ('web', 'registry.example/kubeclaw-channel-web@sha256:1111111111111111111111111111111111111111111111111111111111111111', 'brokered', 'oidc_jwt', '{}'::jsonb, ARRAY['oidc-token']) \
         ON CONFLICT (type) DO UPDATE SET verification = 'oidc_jwt', allowed_entries = ARRAY['oidc-token']",
    )?;

    // Two DIFFERENT capabilities: one the positive half will be allowed to
    // call (via the "authors" group this identity is really in), one the
    // negative half will be refused (via a group it is really not in) --
    // never the same capability, so a bug that only checked "is there ANY
    // grant" rather than "is there a grant via THIS group" could not pass
    // both halves by accident.
    //
    // The ALLOWED one is deliberately the literal name "echo", not
    // pid-suffixed like every other capability/role/group name in this
    // test: `reference/capability-echo`'s own identity-token verification
    // pins the token's `aud` to its own `KUBECLAW_CAPABILITY_NAME`
    // (spec S5, cross-capability replay rejection), and this e2e cluster's
    // shared `capability-echo` Deployment is built with that env var fixed
    // to `"echo"` (e2e/manifests/capability-echo.yaml) -- the same reason
    // every OTHER e2e test that actually DISPATCHES through this fixture
    // (capability.rs, attachments.rs) registers it under that exact
    // literal name too. A dynamically pid-suffixed name here would mint a
    // token this fixture's own `aud` check always rejects, which is
    // exactly what happened the first time this test ran for real:
    // `capability unreachable while listing tools ... identity token
    // rejected: InvalidAudience`, fail-open-omitted from the visible list,
    // then "unknown tool" the moment the turn tried to call it -- nothing
    // to do with OIDC, groups, or D4's unverified-ceiling cap (this
    // channel is `oidc_jwt`-verified throughout, so that cap never even
    // applies here). The REFUSED capability never needs to be dispatched
    // at all (authorize() denies it before any network call), so it stays
    // pid-suffixed for the same isolation reason every other name in this
    // test is.
    let allowed_capability = "echo".to_string();
    let refused_capability = format!("groups-rbac-refused-{pid}");
    let channel_credential = seed_e2e_fixture_web_channel(
        "web-e2e",
        "web-native-unused",
        &[
            (allowed_capability.as_str(), CAPABILITY_ENDPOINT, &[]),
            (refused_capability.as_str(), CAPABILITY_ENDPOINT, &[]),
        ],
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
    let workload_token = minted.token.clone();

    create_binary_secret_multi(
        "channel-web-credentials",
        &[
            ("credential", channel_credential.as_bytes()),
            ("token", workload_token.as_bytes()),
        ],
    )?;

    kubectl(&[
        "-n",
        NAMESPACE,
        "rollout",
        "restart",
        "deployment/channel-web",
    ])
    .context("restarting channel-web after seeding its credentials Secret")?;
    kubectl(&[
        "-n",
        NAMESPACE,
        "rollout",
        "status",
        "deployment/channel-web",
        "--timeout=120s",
    ])
    .context("channel-web never became ready after its credentials Secret was seeded")?;
    wait_for_ready("dex")?;
    wait_for_ready("capability-echo")?;

    let dex_pf = PortForward::start("dex", 5556)?;
    let web_pf = PortForward::start("channel-web", 8080)?;
    let dex_base = format!("http://127.0.0.1:{}", dex_pf.local_port);
    let web_base = format!("http://127.0.0.1:{}", web_pf.local_port);
    let client = reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;

    let conversation = format!("conv-groups-rbac-{pid}");
    let id_token = login_via_dex(&client, &dex_base, &web_base, &conversation)
        .context("driving the OIDC Authorization Code + PKCE flow against the real Dex")?;

    // First message: JIT-provisions this fixed mock identity if nothing
    // has ever linked it yet, and -- the property under test -- this is
    // also exactly the call that runs `reconcile_groups` against THIS
    // login's own `groups: ["authors"]` claim (channel/mod.rs's
    // `verify_and_resolve_oidc_principal`, on every oidc_jwt turn), so
    // membership is self-healing on every run regardless of what a prior
    // run's (deliberately incomplete) cleanup left behind.
    let jit_resp = post_message(
        &client,
        &web_base,
        &id_token,
        &conversation,
        "hello",
        &format!("turn-groups-jit-{pid}"),
    )?;
    assert!(
        jit_resp.status().is_success(),
        "a verified-but-zero-grant turn must still complete, not error: {}",
        jit_resp.status()
    );

    let (principal_id, principal_username) = find_oidc_provisioned_user()?;
    assert!(
        principal_username.starts_with(&format!("oidc:{DEX_ISSUER}:")),
        "a JIT-provisioned username must be 'oidc:<issuer>:<subject>': {principal_username}"
    );

    // Direct proof the sync really happened, sourced from the verified
    // issuer -- not merely "some row named authors exists".
    let group_source = psql_scalar(&format!(
        "SELECT gm.source FROM group_member gm JOIN \"group\" g ON g.id = gm.group_id \
         WHERE gm.user_id = '{principal_id}' AND g.name = 'authors'"
    ))?;
    assert_eq!(
        group_source,
        format!("oidc:{DEX_ISSUER}"),
        "the 'authors' membership must be sourced from the verified issuer, proving it came \
         from reconcile_groups against a real ID token, not any other path"
    );

    // Role 1 (positive): grants the allowed capability to group
    // "authors" -- this identity's real, IdP-verified membership -- and
    // to the channel's own ceiling (both halves of the intersection
    // `SqlPolicyEngine::authorize` requires).
    let role_name = format!("d5-groups-role-{pid}");
    let role_file = write_json_file(
        "role",
        &serde_json::json!({"permissions": [
            {"verb": "invoke", "resource": format!("capability:{allowed_capability}")}
        ]}),
    );
    // Role 2 (negative): grants the refused capability to a group this
    // identity is NOT a member of. Any name other than "authors" works --
    // Dex's mockCallback only ever claims `["authors"]` -- so this proves
    // "wrong group" rather than merely "no grant exists" (the positive
    // half above already proves a grant CAN reach this principal).
    let negative_group = format!("editors-{pid}");
    let negative_role_name = format!("d5-groups-role-refused-{pid}");
    let negative_role_file = write_json_file(
        "role-refused",
        &serde_json::json!({"permissions": [
            {"verb": "invoke", "resource": format!("capability:{refused_capability}")}
        ]}),
    );

    let cleanup = GroupRbacCleanup {
        admin_binary: minted.admin_binary.clone(),
        admin_addr: minted.admin_addr.clone(),
        token: minted.admin_token.clone(),
        role: role_name.clone(),
        negative_role: negative_role_name.clone(),
        negative_group: negative_group.clone(),
        files: vec![role_file.clone(), negative_role_file.clone()],
    };

    let (ok, _out, stderr) = run_admin_cli(
        &minted.admin_binary,
        &minted.admin_addr,
        &[
            "role",
            "put",
            &role_name,
            "--file",
            role_file.to_str().unwrap(),
            "--token",
            &minted.admin_token,
        ],
        None,
    )?;
    if !ok {
        bail!("kubeclaw-admin role put (allowed) failed: {stderr}");
    }
    let (ok, _out, stderr) = run_admin_cli(
        &minted.admin_binary,
        &minted.admin_addr,
        &[
            "binding",
            "create",
            "--role",
            &role_name,
            "--subject-kind",
            "group",
            "--subject",
            "authors",
            "--token",
            &minted.admin_token,
        ],
        None,
    )?;
    if !ok {
        bail!("kubeclaw-admin binding create (group authors) failed: {stderr}");
    }
    let (ok, _out, stderr) = run_admin_cli(
        &minted.admin_binary,
        &minted.admin_addr,
        &[
            "binding",
            "create",
            "--role",
            &role_name,
            "--subject-kind",
            "channel_instance",
            "--subject",
            "web-e2e",
            "--token",
            &minted.admin_token,
        ],
        None,
    )?;
    if !ok {
        bail!("kubeclaw-admin binding create (channel_instance ceiling, allowed) failed: {stderr}");
    }

    let (ok, _out, stderr) = run_admin_cli(
        &minted.admin_binary,
        &minted.admin_addr,
        &[
            "role",
            "put",
            &negative_role_name,
            "--file",
            negative_role_file.to_str().unwrap(),
            "--token",
            &minted.admin_token,
        ],
        None,
    )?;
    if !ok {
        bail!("kubeclaw-admin role put (refused) failed: {stderr}");
    }
    let (ok, _out, stderr) = run_admin_cli(
        &minted.admin_binary,
        &minted.admin_addr,
        &[
            "binding",
            "create",
            "--role",
            &negative_role_name,
            "--subject-kind",
            "group",
            "--subject",
            &negative_group,
            "--token",
            &minted.admin_token,
        ],
        None,
    )?;
    if !ok {
        bail!("kubeclaw-admin binding create (group {negative_group}) failed: {stderr}");
    }
    let (ok, _out, stderr) = run_admin_cli(
        &minted.admin_binary,
        &minted.admin_addr,
        &[
            "binding",
            "create",
            "--role",
            &negative_role_name,
            "--subject-kind",
            "channel_instance",
            "--subject",
            "web-e2e",
            "--token",
            &minted.admin_token,
        ],
        None,
    )?;
    if !ok {
        bail!("kubeclaw-admin binding create (channel_instance ceiling, refused) failed: {stderr}");
    }

    // Positive assertion: a fresh turn, same verified identity -- group
    // "authors" now grants the allowed capability, and the real reply
    // comes back (never a vacuous "no error" check).
    let allowed_resp = post_message(
        &client,
        &web_base,
        &id_token,
        &conversation,
        &format!("CALL_TOOL:{allowed_capability}__echo:{{\"text\":\"groups-rbac-{pid}\"}}"),
        &format!("turn-groups-allowed-{pid}"),
    )?;
    assert!(
        allowed_resp.status().is_success(),
        "channel-web returned {}",
        allowed_resp.status()
    );
    let allowed_body = allowed_resp
        .text()
        .context("reading allowed-turn SSE body")?;
    let allowed_events = parse_sse_events(&allowed_body);
    let allowed_done = allowed_events
        .last()
        .unwrap_or_else(|| panic!("no SSE events at all for the allowed turn: {allowed_body}"));
    let allowed_text = allowed_done["text"].as_str().unwrap_or_default();
    assert!(
        allowed_text.contains(&format!("groups-rbac-{pid}")) && allowed_text.contains(&principal_id),
        "a role bound to the OIDC-verified 'authors' group membership must let the turn call \
         the allowed capability, with the capability's own real reply coming back: {allowed_done:?}"
    );

    // Negative control, SAME test: a role bound to a group this identity
    // is NOT a member of grants nothing, even though a real grant exists
    // for it and even though the channel ceiling for it is also in
    // place -- isolating the group-membership variable specifically,
    // never "no grant exists at all" (which the positive half above
    // already proves this harness can tell apart from a real grant).
    let refused_resp = post_message(
        &client,
        &web_base,
        &id_token,
        &conversation,
        &format!("CALL_TOOL:{refused_capability}__echo:{{\"text\":\"should-not-run\"}}"),
        &format!("turn-groups-refused-{pid}"),
    )?;
    assert!(
        refused_resp.status().is_success(),
        "channel-web returned {}",
        refused_resp.status()
    );
    let refused_body = refused_resp
        .text()
        .context("reading refused-turn SSE body")?;
    let refused_events = parse_sse_events(&refused_body);
    let refused_done = refused_events
        .last()
        .unwrap_or_else(|| panic!("no SSE events at all for the refused turn: {refused_body}"));
    let refused_text = refused_done["text"].as_str().unwrap_or_default();
    assert!(
        refused_text.contains("unknown tool") && refused_text.contains(&refused_capability),
        "a group this identity is not a member of must grant nothing, even with a real role \
         bound to it: {refused_done:?}"
    );

    drop(cleanup);
    Ok(())
}

/// Removes this test's roles, local group and credential file even when an assertion panics.
struct ClaimsCleanup(std::path::PathBuf);
impl Drop for ClaimsCleanup {
    fn drop(&mut self) {
        let _ = psql_scalar("DELETE FROM role WHERE name LIKE 'e2e-claims-grant-%'");
        let _ = psql_scalar("DELETE FROM \"group\" WHERE name = 'secret-club'");
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Spec §9.3. VERIFIED half: an OIDC user with IdP groups on a verified channel: `echo` (declares
/// username + groups with a prefix filter) receives EXACTLY those claims; a tool declaring email gets
/// the identity file with email; an undeclared claim never appears; a tool with no declaration gets
/// no file. UNVERIFIED half: the SAME capability with a broader declaration, called over an
/// unverified http channel, receives only `channel_verified: false` -- and the verified half above
/// is the proof the capability does return claims when the channel is verified.
#[test]
fn claims_follow_the_channels_trust_level_and_the_manifest_declaration() -> Result<()> {
    let ring = broker_and_coordinator();
    let pid = std::process::id();
    let cred_path = std::env::temp_dir().join(format!("kubeclaw-e2e-claims-cred-{pid}"));
    // Channels/manifests this test seeds and leaves behind are reset by the next re-seed.
    let _cleanup = ClaimsCleanup(cred_path.clone());
    psql_scalar(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features, allowed_entries) \
         VALUES ('web', 'registry.example/kubeclaw-channel-web@sha256:1111111111111111111111111111111111111111111111111111111111111111', 'brokered', 'oidc_jwt', '{}'::jsonb, ARRAY['oidc-token']) \
         ON CONFLICT (type) DO UPDATE SET verification = 'oidc_jwt', allowed_entries = ARRAY['oidc-token']",
    )?;
    let channel_credential = seed_e2e_fixture_with_capability_and_type(
        "web-e2e",
        "web",
        "web-native-unused",
        &[],
        &[("echo", CAPABILITY_ENDPOINT, &[])],
        &[
            "--capability-identity-claims",
            r#"echo:{"username":true,"groups":{"prefixes":["auth"]}}"#,
            "--register-tool",
            "identity_probe:tool-workspace-read:e2e:",
            "--tool-identity-claims",
            r#"identity_probe:{"email":true}"#,
            "--register-tool",
            "identity_probe_plain:tool-workspace-read:e2e:",
        ],
    )?;
    psql_scalar("UPDATE channel_manifest SET verification = 'oidc_jwt' WHERE type = 'web'")?;
    // A long timeout so the identity file's exp (timeout + 15 s) outlives the test's own checks.
    psql_scalar("UPDATE tool_manifest SET timeout_seconds = 120 WHERE name IN ('identity_probe', 'identity_probe_plain')")?;
    let session = start_oidc_web_session(&channel_credential, &format!("conv-claims-{pid}"))?;

    // First message: JIT-provisions the identity and runs `reconcile_groups` for this login's `groups: ["authors"]`.
    session.say("hello", &format!("turn-claims-jit-{pid}"))?;
    let (principal_id, username) = find_oidc_provisioned_user()?;
    let email = psql_scalar(&format!(
        "SELECT coalesce(email, '') FROM \"user\" WHERE id = '{principal_id}'"
    ))?;
    // A LOCAL group the capability's `auth` prefix must filter out (and no declaration asks for).
    psql_scalar(&format!(
        "WITH g AS (INSERT INTO \"group\" (name) VALUES ('secret-club') \
                    ON CONFLICT (name) DO UPDATE SET name = EXCLUDED.name RETURNING id) \
         INSERT INTO group_member (group_id, user_id, source) \
         SELECT id, '{principal_id}', 'local' FROM g ON CONFLICT (group_id, user_id) DO NOTHING"
    ))?;
    grant_resources_to_oidc_principal(
        &principal_id,
        &[
            "capability:echo",
            "tool:identity_probe",
            "tool:identity_probe_plain",
        ],
    )?;

    // --- verified: the capability gets exactly the declared claims, filtered ---
    let text = session.say(
        "CALL_TOOL:echo__whoami:{}",
        &format!("turn-claims-cap-{pid}"),
    )?;
    assert_eq!(
        first_json_object(&text)?,
        serde_json::json!({
            "channel_verified": true,
            "channel_trust": "verified",
            "username": username,
            "groups": [{"name": "authors", "source": format!("oidc:{DEX_ISSUER}")}],
        }),
        "exactly username + the `auth`-prefixed groups: no email (undeclared), no secret-club (filtered): {text}"
    );

    // --- verified: the tool gets the identity file with email only ---
    let text = session.say(
        "CALL_TOOL:identity_probe:{\"show_identity\":true}",
        &format!("turn-claims-tool-{pid}"),
    )?;
    let token = text
        .split("identity_token=")
        .nth(1)
        .with_context(|| format!("the tool reported no identity token: {text}"))?
        .split_whitespace()
        .next()
        .context("empty identity token")?
        .to_string();
    let c = ring
        .verifying_only()
        .verify_identity(&token, "tool:identity_probe")
        .context("the identity file verifies for aud = tool:<name>")?;
    assert_eq!(c.principal, principal_id);
    assert_eq!(c.channel_verified, Some(true));
    let expected_email = if email.is_empty() {
        None
    } else {
        Some(email.clone())
    };
    assert_eq!(
        c.email,
        Some(expected_email),
        "email was declared (null if the IdP gave none)"
    );
    assert_eq!(
        (c.username, c.groups),
        (None, None),
        "username and groups were NOT declared by the tool"
    );
    assert!(
        ring.verifying_only()
            .verify_identity(&token, "tool:identity_probe_plain")
            .is_err(),
        "pinned to its own audience"
    );
    assert!(
        ring.verifying_only()
            .verify_identity(&token, "identity_probe")
            .is_err(),
        "the bare name (a would-be same-named capability) must reject it"
    );

    // --- verified positive control: a tool with NO declaration gets no file at all ---
    let text = session.say(
        "CALL_TOOL:identity_probe_plain:{\"show_identity\":true}",
        &format!("turn-claims-plain-{pid}"),
    )?;
    assert!(
        text.contains("identity_file=absent"),
        "an undeclared tool must get no identity file: {text}"
    );

    // --- UNVERIFIED: same capability, broader declaration, over the unverified http channel ---
    let credential = seed_e2e_fixture_with_capability_and(
        "http-e2e-claims-unv",
        "claims-unverified-user",
        &["capability:echo"],
        &[("echo", CAPABILITY_ENDPOINT, &[])],
        &[
            "--capability-identity-claims",
            r#"echo:{"username":true,"email":true,"groups":true}"#,
        ],
    )?;
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let _ = std::fs::remove_file(&cred_path);
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&cred_path)?
            .write_all(credential.as_bytes())?;
    }
    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start(
        &binary,
        &format!("http://127.0.0.1:{}", coord_pf.local_port),
        "http-e2e-claims-unv",
        &cred_path,
    )?;
    let resp = reqwest::blocking::Client::new()
        .post(format!("http://{}/message", adapter.http_addr))
        .json(&serde_json::json!({
            "user": "e2e-user", "conversation": format!("conv-claims-unv-{pid}"),
            "text": "CALL_TOOL:echo__whoami:{}", "idempotency_key": format!("turn-claims-unv-{pid}")
        }))
        .timeout(Duration::from_secs(90))
        .send()
        .context("POST /message failed")?;
    let text = final_text(resp)?;
    let claims = first_json_object(&text)?;
    let obj = claims
        .as_object()
        .with_context(|| format!("claims JSON is not an object: {text}"))?;
    assert_eq!(
        obj.get("channel_verified"),
        Some(&serde_json::json!(false)),
        "{text}"
    );
    assert_eq!(
        obj.get("channel_trust"),
        Some(&serde_json::json!("unverified")),
        "{text}"
    );
    for absent in ["username", "email", "groups"] {
        assert!(
            !obj.contains_key(absent),
            "{absent} must not be disclosed on an unverified channel: {text}"
        );
    }
    Ok(())
}

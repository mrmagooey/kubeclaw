// e2e/tests/conversation_ownership.rs
//
// S1.8 (#51 conversation ownership, #52 principal erasure) driven through the
// real cluster: the oidc_jwt web channel (Dex login via channel-web) and the
// real `kubeclaw-admin` CLI against the deployed coordinator.
//
// COMPILE ONLY from the implementing session; the controller runs e2e
// serially (`--test-threads=1`) against a cluster from `./cluster-up.sh`.
//
// Dex's mockCallback issues ONE fixed identity, so a second verified user
// cannot log in. Test 1 therefore rebinds the conversation's owner to another
// user row through Postgres (registry/identity data the coordinator reads
// live per request; never a running pod's in-memory state) and lets the real
// Dex user name the ref again.
mod support;

use anyhow::{bail, Context, Result};
use kubeclaw_broker::KeyRing;

use support::*;

const CAPABILITY_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";

fn broker_and_coordinator() -> &'static KeyRing {
    static KEYRING: std::sync::OnceLock<KeyRing> = std::sync::OnceLock::new();
    KEYRING.get_or_init(|| {
        adopt_or_bring_up().map(|(ring, _)| ring)
            .expect("bring up the shared signing key, broker and coordinator")
    })
}

/// A logged-in admin CLI session; the port-forwards live as long as it does.
struct Admin {
    binary: std::path::PathBuf,
    addr: String,
    token: String,
    _pf: PortForward,
    _pg: PortForward,
}

fn admin_login(user: &str) -> Result<Admin> {
    let password = "correct-horse-battery-own-e2e";
    let pg = PortForward::start("postgres", 5432)?;
    let url = format!(
        "postgres://kubeclaw:kubeclaw-e2e-password@127.0.0.1:{}/kubeclaw",
        pg.local_port
    );
    seed_local_admin_if_missing(&url, user, password)?;
    let pf = PortForward::start("coordinator", 9002)?;
    let addr = format!("http://127.0.0.1:{}", pf.local_port);
    let binary = admin_cli_binary()?;
    let (ok, token, stderr) = run_admin_cli(
        &binary,
        &addr,
        &["login", "--username", user, "--password-stdin"],
        Some(&format!("{password}\n")),
    )?;
    if !ok {
        bail!("kubeclaw-admin login failed: {stderr}");
    }
    Ok(Admin {
        binary,
        addr,
        token,
        _pf: pf,
        _pg: pg,
    })
}

impl Admin {
    /// `--token` is a per-subcommand flag, so it goes after the subcommand words.
    fn run(&self, args: &[&str]) -> Result<(bool, String, String)> {
        let mut full: Vec<&str> = args.to_vec();
        full.push("--token");
        full.push(&self.token);
        run_admin_cli(&self.binary, &self.addr, &full, None)
    }
}

/// Best-effort row cleanup on Drop (fires on assertion panics too). Deletes users by username;
/// a user delete cascades the conversations it owns.
struct Cleanup {
    usernames: Vec<String>,
    /// Conversation refs this test created (deleted by ref; messages cascade).
    refs: Vec<String>,
    /// Delete the Dex-provisioned oidc user too (it is a disabled tombstone after an erase and
    /// would make every later oidc test in the run resolve to a disabled principal).
    oidc_user: bool,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        for r in &self.refs {
            let _ = psql_scalar(&format!(
                "DELETE FROM conversation WHERE conversation_ref = '{r}'"
            ));
        }
        for u in &self.usernames {
            let _ = psql_scalar(&format!("DELETE FROM \"user\" WHERE username = '{u}'"));
        }
        if self.oidc_user {
            let _ = psql_scalar(&format!(
                "DELETE FROM \"user\" WHERE username LIKE 'oidc:{DEX_ISSUER}:%'"
            ));
        }
    }
}

/// A previous crashed run may have left the Dex user as a disabled tombstone; clear it so the
/// first login of this test re-provisions an active user.
fn clear_stale_oidc_tombstone() -> Result<()> {
    psql_scalar(&format!(
        "DELETE FROM \"user\" WHERE username LIKE 'oidc:{DEX_ISSUER}:%' AND status = 'disabled'"
    ))?;
    Ok(())
}

fn web_session(conv: &str) -> Result<OidcWebSession> {
    psql_scalar(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features, allowed_entries) \
         VALUES ('web', 'registry.example/kubeclaw-channel-web@sha256:1111111111111111111111111111111111111111111111111111111111111111', 'brokered', 'oidc_jwt', '{}'::jsonb, ARRAY['oidc-token']) \
         ON CONFLICT (type) DO UPDATE SET verification = 'oidc_jwt', allowed_entries = ARRAY['oidc-token']",
    )?;
    let cred = seed_e2e_fixture_with_capability_and_type(
        "web-e2e",
        "web",
        "web-native-unused",
        &[],
        &[("echo", CAPABILITY_ENDPOINT, &[])],
        &[],
    )?;
    psql_scalar("UPDATE channel_manifest SET verification = 'oidc_jwt' WHERE type = 'web'")?;
    start_oidc_web_session(&cred, conv)
}

/// User-role rows only: a late-stored assistant reply must not flake the "refused message not stored" check.
fn message_count(conv: &str) -> Result<String> {
    psql_scalar(&format!(
        "SELECT count(*) FROM message m JOIN conversation c ON c.id = m.conversation_id \
         WHERE c.conversation_ref = '{conv}' AND m.role = 'user'"
    ))
}

#[test]
fn a_second_verified_user_naming_the_first_users_conversation_is_refused() -> Result<()> {
    support::ensure_control_plane()?;
    let _ring = broker_and_coordinator();
    clear_stale_oidc_tombstone()?;
    let pid = std::process::id();
    let other = format!("other-owner-{pid}");
    let _cleanup = Cleanup {
        usernames: vec![other.clone()],
        refs: vec![format!("conv-own-{pid}")],
        oidc_user: false,
    };
    let conv = format!("conv-own-{pid}");
    let session = web_session(&conv)?;
    let first = session.say("remember: pineapple", &format!("own-a1-{pid}"))?;
    assert!(
        !first.contains("conversation_not_owned"),
        "the first user owns the ref: {first}"
    );
    let owner = psql_scalar(&format!(
        "SELECT coalesce(owner_principal::text, '') FROM conversation WHERE conversation_ref = '{conv}'"
    ))?;
    let (dex_id, _dex_name) = find_oidc_provisioned_user()?;
    assert_eq!(
        owner, dex_id,
        "an oidc 1:1 conversation is owned by its creator, the Dex user"
    );
    // Rebind the owner to another user row; the real Dex user then names the ref again.
    let rebound = psql_scalar(&format!(
        "WITH u AS (INSERT INTO \"user\" (username, status) VALUES ('{other}', 'active') RETURNING id), \
         upd AS (UPDATE conversation SET owner_principal = (SELECT id FROM u) \
                 WHERE conversation_ref = '{conv}' RETURNING 1) \
         SELECT count(*) FROM upd"
    ))?;
    assert_eq!(rebound, "1", "exactly one conversation was rebound");
    let before = message_count(&conv)?;
    let refused = session.say("let me in", &format!("own-a2-{pid}"))?;
    assert!(refused.contains("conversation_not_owned"), "{refused}");
    let after = message_count(&conv)?;
    assert_eq!(before, after, "the refused message was not stored");
    Ok(())
}

#[test]
fn the_operator_can_find_bind_and_erase_a_legacy_conversation() -> Result<()> {
    support::ensure_control_plane()?;
    let _ring = broker_and_coordinator();
    clear_stale_oidc_tombstone()?;
    let pid = std::process::id();
    let admin_name = format!("own-admin-{pid}");
    let _cleanup = Cleanup {
        usernames: vec![admin_name.clone()],
        refs: vec![format!("legacy-{pid}"), format!("conv-legacy-seed-{pid}")],
        oidc_user: false,
    };
    let admin = admin_login(&admin_name)?;
    let session = web_session(&format!("conv-legacy-seed-{pid}"))?;
    session.say("hello", &format!("leg-warm-{pid}"))?; // provisions the oidc user
    let (_principal_id, username) = find_oidc_provisioned_user()?;
    let legacy_ref = format!("legacy-{pid}");
    psql_scalar(&format!(
        "WITH i AS (INSERT INTO conversation (channel_instance_id, conversation_ref) \
         VALUES ('web-e2e', '{legacy_ref}') RETURNING 1) SELECT count(*) FROM i"
    ))?;
    let (ok, out, err) = admin.run(&[
        "conversation",
        "ls",
        "--unowned",
        "--channel-instance",
        "web-e2e",
        "--ref",
        &legacy_ref,
    ])?;
    assert!(
        ok && out.contains(&legacy_ref),
        "ls --unowned lists the legacy conversation: {out} / {err}"
    );
    let id = psql_scalar(&format!(
        "SELECT id FROM conversation WHERE conversation_ref = '{legacy_ref}'"
    ))?;
    let (ok, _o, e) = admin.run(&["conversation", "set-owner", &id, &username])?;
    assert!(ok, "set-owner binds a NULL-owner conversation: {e}");
    assert_eq!(
        psql_scalar(&format!(
            "SELECT u.username FROM conversation c JOIN \"user\" u ON u.id = c.owner_principal WHERE c.id = '{id}'"
        ))?,
        username
    );
    let (ok, out, e) = admin.run(&[
        "conversation",
        "ls",
        "--unowned",
        "--channel-instance",
        "web-e2e",
        "--ref",
        &legacy_ref,
    ])?;
    assert!(
        ok && !out.contains(&legacy_ref),
        "a bound conversation is no longer listed as unowned: {out} / {e}"
    );
    let (ok, _o, e) = admin.run(&["conversation", "set-owner", &id, &username])?;
    assert!(
        !ok && e.contains("already has an owner"),
        "a second bind is refused (conversation_already_owned): {e}"
    );
    let (ok, o, e) = admin.run(&["conversation", "get", &id])?;
    assert!(ok && o.contains(&id) && o.contains(&username), "get shows the bound row: {o} / {e}");
    let (ok, _o, e) = admin.run(&["conversation", "rm", &id])?;
    assert!(ok, "rm erases it: {e}");
    assert_eq!(
        psql_scalar(&format!(
            "SELECT count(*) FROM conversation WHERE conversation_ref = '{legacy_ref}'"
        ))?,
        "0"
    );
    // Deleting an absent conversation is a 204 now; that it is gone is asserted by the get below.
    let (ok, _o, e) = admin.run(&["conversation", "rm", &id])?;
    assert!(ok, "a second rm of an absent conversation is a 204: {e}");
    let (ok, _o, e) = admin.run(&["conversation", "get", &id])?;
    assert!(
        !ok && e.starts_with("not found: ") && e.contains("(not_found"),
        "get of an erased conversation is a coded 404: {e}"
    );
    Ok(())
}

#[test]
fn disable_then_erase_then_signing_in_again_is_refused_and_provisions_nothing() -> Result<()> {
    support::ensure_control_plane()?;
    let _ring = broker_and_coordinator();
    clear_stale_oidc_tombstone()?;
    let pid = std::process::id();
    let admin_name = format!("own-admin2-{pid}");
    // The erased oidc user stays behind as a disabled tombstone; remove it so later tests re-provision.
    let _cleanup = Cleanup {
        usernames: vec![admin_name.clone()],
        refs: vec![format!("conv-erase-{pid}")],
        oidc_user: true,
    };
    let admin = admin_login(&admin_name)?;
    let conv = format!("conv-erase-{pid}");
    let session = web_session(&conv)?;
    session.say("hello", &format!("er-warm-{pid}"))?;
    let (principal_id, username) = find_oidc_provisioned_user()?;
    let conv_id = psql_scalar(&format!(
        "SELECT id FROM conversation WHERE conversation_ref = '{conv}'"
    ))?;
    let owned_by_ref = |r: &str| {
        psql_scalar(&format!(
            "SELECT count(*) FROM conversation WHERE conversation_ref = '{r}' AND owner_principal = '{principal_id}'"
        ))
    };
    assert_eq!(
        owned_by_ref(&conv)?,
        "1",
        "precondition: the oidc user owns the conversation this test created"
    );
    let (ok, _o, e) = admin.run(&["user", "erase", &username])?;
    assert!(
        !ok && e.contains("disable the user first"),
        "erase needs the user disabled first (user_not_disabled): {e}"
    );
    let (ok, _o, e) = admin.run(&["user", "disable", &username])?;
    assert!(ok, "{e}");
    let users_before = psql_scalar("SELECT count(*) FROM \"user\"")?;
    let (ok, out, e) = admin.run(&["user", "erase", &username])?;
    assert!(ok, "{e}");
    assert!(out.contains("conversations_erased"), "{out}");
    assert_eq!(owned_by_ref(&conv)?, "0");
    // History answers NOT_FOUND for a ref with no conversation row (web has no history vehicle route, so the
    // lookup History performs is asserted directly): the erased ref is gone, messages included.
    assert_eq!(
        psql_scalar(&format!(
            "SELECT count(*) FROM conversation WHERE channel_instance_id = 'web-e2e' AND conversation_ref = '{conv}'"
        ))?,
        "0",
        "History for the erased ref has nothing to find (NOT_FOUND)"
    );
    assert_eq!(
        psql_scalar(&format!(
            "SELECT count(*) FROM message WHERE conversation_id = '{conv_id}'"
        ))?,
        "0"
    );
    assert_eq!(
        psql_scalar(&format!(
            "SELECT status || '/' || coalesce(email, '-') FROM \"user\" WHERE id = '{principal_id}'"
        ))?,
        "disabled/-",
        "the row survives as a disabled, email-less tombstone"
    );
    // The same verified identity resolves to the disabled tombstone: refused, nothing provisioned.
    let refused = session.say("am I back?", &format!("er-after-{pid}"))?;
    assert!(refused.contains("identity_invalid"), "{refused}");
    assert_eq!(
        psql_scalar("SELECT count(*) FROM \"user\"")?,
        users_before,
        "no user row was provisioned"
    );
    assert_eq!(
        psql_scalar(&format!(
            "SELECT count(*) FROM conversation WHERE conversation_ref = '{conv}'"
        ))?,
        "0",
        "the refused sign-in created no conversation"
    );
    Ok(())
}

#[test]
fn re_seeding_the_web_fixture_succeeds_while_its_user_owns_a_conversation() -> Result<()> {
    support::ensure_control_plane()?;
    let _ring = broker_and_coordinator();
    clear_stale_oidc_tombstone()?;
    let pid = std::process::id();
    let _cleanup = Cleanup {
        usernames: vec![],
        refs: vec![format!("conv-reseed-{pid}"), format!("conv-reseed-fixture-{pid}")],
        oidc_user: false,
    };
    let session = web_session(&format!("conv-reseed-{pid}"))?;
    session.say("hello", &format!("rs-1-{pid}"))?; // the oidc user now owns a conversation
    // seed_e2e_fixture deletes the user before the channel instance; a RESTRICT owner FK would fail here (D15).
    // The user seed_e2e_fixture deletes is its principal_username fixture user ("web-native-unused"), not the Dex
    // user: make THAT user own a conversation with a message, so the owner FK is genuinely exercised.
    let ref_ = format!("conv-reseed-fixture-{pid}");
    let created = psql_scalar(&format!(
        "WITH c AS (INSERT INTO conversation (channel_instance_id, conversation_ref, owner_principal) \
         VALUES ('web-e2e', '{ref_}', (SELECT id FROM \"user\" WHERE username = 'web-native-unused')) RETURNING id), \
         m AS (INSERT INTO message (conversation_id, role, content) SELECT id, 'user', '\"x\"'::jsonb FROM c RETURNING 1) \
         SELECT count(*) FROM c, m"
    ))?;
    assert_eq!(created, "1", "the fixture user now owns a conversation with a message");
    seed_e2e_fixture_with_capability_and_type(
        "web-e2e",
        "web",
        "web-native-unused",
        &[],
        &[("echo", CAPABILITY_ENDPOINT, &[])],
        &[],
    )
    .context("re-seeding with an owned conversation present")?;
    assert_eq!(
        psql_scalar(&format!(
            "SELECT count(*) FROM conversation WHERE conversation_ref = '{ref_}'"
        ))?,
        "0",
        "the re-seed cascaded the owned conversation away (D15)"
    );
    assert_eq!(
        psql_scalar("SELECT count(*) FROM message WHERE conversation_id NOT IN (SELECT id FROM conversation)")?,
        "0"
    );
    Ok(())
}

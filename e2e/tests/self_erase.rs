// e2e/tests/self_erase.rs
//
// Data governance part C (docs/specs/2026-12-01-v2-data-governance.md section 8): user self-erasure by `/forget-me`, confirmed by
// `ERASE ME`, through a real channel adapter on the cluster (the reference device vehicle, an `adapter_attested` instance whose
// linked identity counts as verified: `weak_sender` is Some). A fresh human user with a linked ACI and one owned conversation sends
// `/forget-me`, gets the request text, sends `ERASE ME`, gets the final text; afterwards the account is a disabled tombstone, its owned
// conversation is gone, its audit rows carry `via = 'self'` and later messages are refused.
//
// Enabled by `KUBECLAW_SELF_ERASE=true` in e2e/manifests/kustomization.yaml (the command is opt-in, parsed only for the exact message
// `/forget-me`, and no other suite sends it, so the overlay setting changes nothing else). Needs the overlay applied and the
// coordinator restarted (`kubectl --context kubeclaw-e2e apply -k e2e/manifests`). Run with `--test-threads=1`.
mod support;

use std::time::Duration;

use anyhow::{ensure, Result};
use support::device::*;
use support::*;

const REQUEST_TAIL: &str = "Reply ERASE ME within 2 minutes to confirm.";
const REQUEST_HEAD: &str = "Erase your account data? This permanently erases:";
const FINAL_TEXT: &str = "Your account is being erased. Messages you send from now on are refused.";

/// Removes the fresh user and everything the test hung on it (best effort, on Drop so a panic still cleans up).
struct Cleanup {
    username: String,
    aci: String,
}
impl Drop for Cleanup {
    fn drop(&mut self) {
        let u = &self.username;
        let _ = psql_scalar(&format!(
            "DELETE FROM principal_lifecycle_outbox WHERE principal IN (SELECT id FROM \"user\" WHERE username = '{u}')"
        ));
        let _ = psql_scalar(&format!(
            "DELETE FROM self_erase_request WHERE principal IN (SELECT id FROM \"user\" WHERE username = '{u}')"
        ));
        let _ = psql_scalar(&format!(
            "DELETE FROM identity WHERE provider = 'channel:{DEVICE_INSTANCE}' AND subject = '{}'",
            self.aci
        ));
        let _ = psql_scalar(&format!(
            "DELETE FROM quota_bucket WHERE principal IN (SELECT id FROM \"user\" WHERE username = '{u}')"
        ));
        let _ = psql_scalar(&format!("DELETE FROM \"user\" WHERE username = '{u}'"));
    }
}

fn conversation_rows(env: &DeviceEnv, conv: &str) -> Result<String> {
    env.admin_cli(&[
        "conversation",
        "ls",
        "--instance",
        DEVICE_INSTANCE,
        "--ref",
        conv,
    ])
}

#[test]
fn forget_me_then_erase_me_erases_the_account_through_a_real_channel() -> Result<()> {
    let env = device_env();
    let pid = std::process::id();
    let username = format!("e2e-forget-{pid}");
    let aci = fresh_aci();
    let _cleanup = Cleanup {
        username: username.clone(),
        aci: aci.clone(),
    };

    // A fresh human with no grants (an admin-less account is eligible), linked to a fresh ACI on the attested instance. The CTE keeps
    // psql's command tag out of the output.
    let principal = psql_scalar(&format!(
        "WITH i AS (INSERT INTO \"user\" (username, status) VALUES ('{username}', 'active') RETURNING id) SELECT id FROM i"
    ))?;
    ensure!(principal.len() == 36, "a uuid: {principal}");
    psql_scalar(&format!(
        "INSERT INTO quota_bucket (principal, channel_instance_id, kind, tokens, capacity, refill_per_second, updated_at) \
         VALUES ('{principal}', '{DEVICE_INSTANCE}', 'llm_turn', 1000.0, 1000.0, 10.0, now())"
    ))?;
    let provider = format!("channel:{DEVICE_INSTANCE}");
    env.admin_cli(&[
        "link-identity",
        "--provider",
        &provider,
        "--subject",
        &aci,
        "--username",
        &username,
    ])?;

    // The account has one direct conversation (created by its first message; on this vehicle it has no owner_principal, so the erase
    // must find it as a direct conversation only this principal spoke in; whatever the turn answers does not matter here).
    let conv = unique("conv-forget");
    env.say(&aci, &conv, "hello before forgetting")?;
    ensure!(
        !conversation_rows(env, &conv)?.trim().is_empty(),
        "precondition: the fresh user's first message must create its owned conversation {conv}"
    );

    // A confirmation without a pending request is ordinary text (it reaches the model, never the erase).
    let early = env.say(&aci, &conv, "ERASE ME")?;
    assert!(
        !early.text.contains(FINAL_TEXT)
            && early.error_code.as_deref() != Some("self_erase_refused"),
        "ERASE ME without a pending /forget-me must be ordinary text: {early:?}"
    );
    assert_eq!(
        psql_scalar(&format!(
            "SELECT erased_at IS NOT NULL FROM \"user\" WHERE id = '{principal}'"
        ))?,
        "f"
    );

    // /forget-me: the request text, verbatim head and tail, and a pending row.
    let request = env.say(&aci, &conv, "/forget-me")?;
    assert_eq!(request.error_code, None, "{request:?}");
    assert!(
        request.text.starts_with(REQUEST_HEAD) && request.text.ends_with(REQUEST_TAIL),
        "the request text is the fixed prompt: {request:?}"
    );
    assert_eq!(
        psql_scalar(&format!(
            "SELECT count(*) FROM self_erase_request WHERE principal = '{principal}'"
        ))?,
        "1"
    );
    assert_eq!(
        psql_scalar(&format!(
            "SELECT erased_at IS NOT NULL FROM \"user\" WHERE id = '{principal}'"
        ))?,
        "f"
    );

    // ERASE ME: the final reply comes first, then the erase runs detached.
    let confirmed = env.say(&aci, &conv, "ERASE ME")?;
    assert_eq!(confirmed.error_code, None, "{confirmed:?}");
    assert_eq!(confirmed.text, FINAL_TEXT, "{confirmed:?}");

    // The account becomes a disabled tombstone; poll the detached erase.
    let state = wait_until(
        "the self-erase to finish (user erased_at set)",
        Duration::from_secs(60),
        Duration::from_secs(1),
        || {
            let s = psql_scalar(&format!(
                "SELECT status || ',' || (erased_at IS NOT NULL)::text FROM \"user\" WHERE id = '{principal}'"
            ))?;
            Ok((s == "disabled,true").then_some(s))
        },
        || {
            psql_scalar(&format!("SELECT status || ',' || (erased_at IS NOT NULL)::text FROM \"user\" WHERE id = '{principal}'")).unwrap_or_default()
        },
    )?;
    assert_eq!(state, "disabled,true");

    // The owned conversation is gone and the admin API agrees the user cannot come back.
    assert_eq!(
        conversation_rows(env, &conv)?.trim(),
        "",
        "the owned conversation is erased"
    );
    assert!(
        env.admin_cli(&["user", "enable", &username]).is_err(),
        "an erased user stays a disabled tombstone (409 user_erased)"
    );
    assert_eq!(
        psql_scalar(&format!(
            "SELECT count(*) FROM self_erase_request WHERE principal = '{principal}'"
        ))?,
        "0"
    );

    // The audit trail: the self rows (requested, confirmed) carry via = 'self' and the user as principal; no username in the reason.
    for reason in ["self-erase requested", "self-erase confirmed"] {
        assert_eq!(
            psql_scalar(&format!(
                "SELECT count(*) FROM authz_audit WHERE principal = '{principal}' AND via = 'self' AND resource = 'user:{principal}' AND reason = '{reason}'"
            ))?,
            "1",
            "audit row {reason}"
        );
    }
    assert_eq!(
        psql_scalar(&format!(
            "SELECT count(*) FROM authz_audit WHERE reason LIKE '%{username}%' AND via = 'self'"
        ))?,
        "0",
        "the username never appears in a self-erase audit row"
    );

    // Later messages from the sender are refused (the wire never says why). The identity rows are deleted, so the sender resolves to the
    // anonymous principal, which has no access on the channel: `turn_error` "not permitted"; a cluster that still sees the disabled
    // account answers `identity_invalid`. Either is a refusal; a model reply is not.
    let later = env.say(&aci, &unique("conv-after"), "anyone there?")?;
    assert!(
        matches!(
            later.error_code.as_deref(),
            Some("identity_invalid") | Some("turn_error")
        ),
        "a later message from the erased sender is refused: {later:?}"
    );
    if later.error_code.as_deref() == Some("turn_error") {
        assert!(
            later
                .error_message
                .as_deref()
                .is_some_and(|m| m.contains("not permitted")),
            "{later:?}"
        );
    }
    assert!(later.text.is_empty(), "no model reply: {later:?}");
    Ok(())
}

#[test]
fn forget_me_from_an_unlinked_identity_is_refused_and_erases_nothing() -> Result<()> {
    let env = device_env();
    // A native identity with no linked account is anonymous: not eligible (spec 8.2 check 3).
    let ghost = fresh_aci();
    let refused = env.say(&ghost, &unique("conv-ghost"), "/forget-me")?;
    assert_eq!(
        refused.error_code.as_deref(),
        Some("self_erase_refused"),
        "{refused:?}"
    );
    // A refusal is an error reply (empty text): the code and the message carry it.
    assert!(
        refused
            .error_message
            .as_deref()
            .is_some_and(|m| m.contains("not verified well enough")),
        "the unverified refusal message: {refused:?}"
    );
    Ok(())
}

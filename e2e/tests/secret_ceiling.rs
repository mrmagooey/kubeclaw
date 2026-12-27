// e2e/tests/secret_ceiling.rs
//
// The `/secret` command on a weakly authenticated channel needs the channel's ceiling (docs/specs/2026-12-27-v2-secret-channel-gate.md).
// The vehicle is the attested device instance; the usage form (`/secret` alone) needs no secret backend.
// Requires the cluster from `bash e2e/build-images.sh` + `kubectl --context kubeclaw-e2e apply -k e2e/manifests`; every test body
// starts with `device_env()`, whose precondition names that command when the cluster is stale. Serial: `--test-threads=1` (the tests
// change the global attested-ceiling role).
mod support;

use anyhow::{ensure, Result};
use support::device::*;
use support::*;

/// The device fixture's seeded native identity: linked to an enabled user, so the gate (not the not-linked refusal) answers.
const SENDER: &str = "e2e-user";
const REFUSAL: &str =
    "Keys cannot be set from this channel. Use a verified channel or ask your operator.";
const REVOKE_NOTE: &str =
    " If you pasted a key in a group conversation, revoke it at the provider.";
const USAGE: &str = "To store a key for a service:";

fn role_name() -> String {
    format!("e2e-secret-ceiling-{}", std::process::id())
}

/// Removes the secret grants from the attested ceiling and drops this file's instance role.
fn clear_secret_grants(env: &DeviceEnv) -> Result<()> {
    set_ceiling_role(env, "attested-ceiling", &[], &["secret:user", "secret:*"])?;
    psql_scalar(&format!("DELETE FROM role WHERE name = '{}'", role_name()))?;
    // Roles other files (or a killed run) left bound to the device instance must not already hold the instance half.
    psql_scalar(&format!(
        "DELETE FROM role_permission WHERE resource IN ('secret:user', 'secret:*') AND role_id IN \
         (SELECT role_id FROM role_binding WHERE subject_kind = 'channel_instance' AND subject_id = '{DEVICE_INSTANCE}')"
    ))?;
    Ok(())
}

/// Removes the role bound to the device instance when dropped.
struct RoleGuard;
impl Drop for RoleGuard {
    fn drop(&mut self) {
        let _ = psql_scalar(&format!("DELETE FROM role WHERE name = '{}'", role_name()));
    }
}

/// A role holding `invoke <resource>`, bound to the device instance (the instance half of the ceiling).
fn bind_instance_grant(resource: &str) -> Result<RoleGuard> {
    let role = role_name();
    psql_scalar(&format!("DELETE FROM role WHERE name = '{role}'"))?;
    psql_scalar(&format!("INSERT INTO role (name) VALUES ('{role}')"))?;
    psql_scalar(&format!(
        "INSERT INTO role_permission (role_id, verb, resource) SELECT id, 'invoke', '{resource}' FROM role WHERE name = '{role}'"
    ))?;
    psql_scalar(&format!(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) SELECT id, 'channel_instance', '{DEVICE_INSTANCE}' FROM role WHERE name = '{role}'"
    ))?;
    Ok(RoleGuard)
}

/// Clears the secret grants again when dropped, so no other file inherits them.
struct GrantGuard(&'static DeviceEnv);
impl Drop for GrantGuard {
    fn drop(&mut self) {
        let _ = clear_secret_grants(self.0);
    }
}

/// A message as the seeded user; a consumed `/secret` refusal carries its words in `error_message`, so they are moved into `text`.
fn say_kind(env: &DeviceEnv, kind: &str, text: &str) -> Result<Reply> {
    let conv = unique("conv-secret-ceiling");
    let mut reply = env.say_full(SENDER, &conv, kind, text, "", &unique("m"))?;
    if reply.text.is_empty() {
        if let Some(m) = &reply.error_message {
            reply.text = m.clone();
        }
    }
    Ok(reply)
}

fn audit_high_water() -> Result<i64> {
    Ok(psql_scalar("SELECT coalesce(max(id), 0) FROM authz_audit")?
        .trim()
        .parse()?)
}

fn assert_refused(reply: &Reply, step: &str) -> Result<()> {
    ensure!(
        reply.error_code.as_deref() == Some("secret_refused") && reply.text == REFUSAL,
        "{step}: expected the gate refusal, got {reply:?}"
    );
    Ok(())
}

fn assert_usage(reply: &Reply, step: &str) -> Result<()> {
    ensure!(
        reply.error_code.is_none() && reply.text.contains(USAGE),
        "{step}: expected the usage text, got {reply:?}"
    );
    Ok(())
}

#[test]
fn a_weak_channel_refuses_secret_until_both_roles_grant_it() -> Result<()> {
    let env = device_env();
    let _grants = GrantGuard(env);
    clear_secret_grants(env)?;
    let before = audit_high_water()?;

    // Neither half: refused, and exactly one deny row names the reason.
    assert_refused(&say_kind(env, "direct", "/secret")?, "no grant")?;
    let rows = psql_scalar(&format!(
        "SELECT count(*) FROM authz_audit WHERE id > {before} AND resource = 'secret:user' AND verdict = 'deny' \
         AND reason = 'refused;reason=channel_not_verified' AND via = 'channel:{DEVICE_INSTANCE}'"
    ))?;
    ensure!(
        rows.trim() == "1",
        "one deny audit row expected, found {rows}"
    );

    // The cap half alone is not enough.
    set_ceiling_role(env, "attested-ceiling", &["secret:user"], &[])?;
    assert_refused(&say_kind(env, "direct", "/secret")?, "cap grant only")?;

    // Both halves: the usage text (positive control).
    let _role = bind_instance_grant("secret:user")?;
    assert_usage(&say_kind(env, "direct", "/secret")?, "both halves")?;

    // Removing the cap half refuses again.
    set_ceiling_role(env, "attested-ceiling", &[], &["secret:user"])?;
    assert_refused(&say_kind(env, "direct", "/secret")?, "cap grant removed")?;

    // A wildcard in both halves works.
    drop(_role);
    let _wild = bind_instance_grant("secret:*")?;
    set_ceiling_role(env, "attested-ceiling", &["secret:*"], &[])?;
    assert_usage(
        &say_kind(env, "direct", "/secret")?,
        "wildcard in both halves",
    )?;
    Ok(())
}

#[test]
fn a_group_secret_on_the_weak_instance_gets_the_refusal_and_the_revoke_note() -> Result<()> {
    let env = device_env();
    let _grants = GrantGuard(env);
    clear_secret_grants(env)?;
    // A store form: a value may have been pasted into the group, so the revoke note follows the refusal.
    let reply = say_kind(env, "group", "/secret acme sk-e2e-group")?;
    ensure!(
        reply.text == format!("{REFUSAL}{REVOKE_NOTE}"),
        "a group store form gets the refusal and the revoke note: {reply:?}"
    );
    // The bare usage form carries no value, so it gets the refusal alone.
    let reply = say_kind(env, "group", "/secret")?;
    ensure!(
        reply.text == REFUSAL,
        "a bare group /secret gets the refusal alone: {reply:?}"
    );
    Ok(())
}

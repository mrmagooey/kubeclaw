// e2e/tests/device_identity.rs
//
// G7 (docs/specs/2026-10-09-v2-device-bound-identity.md): device-bound channel identity, through the reference vehicle.
// Requires the cluster from `bash e2e/build-images.sh` + `kubectl --context kubeclaw-v2 apply -k e2e/manifests`; every test
// body starts with `device_env()`, whose precondition names that command when the cluster is stale. Serial: `--test-threads=1`
// (the tests share the global attested-ceiling role).
mod support;

use anyhow::Result;
use support::device::*;
use support::*;

/// Smoke (Task 0): the vehicle registers, a DM as the seeded native identity reaches the real coordinator and the reply comes back.
#[test]
fn a_device_vehicle_dm_from_the_seeded_identity_gets_a_reply() -> Result<()> {
    let env = device_env();
    let conv = unique("conv-smoke");
    let reply = env.say("e2e-user", &conv, "hello")?;
    assert_eq!(
        reply.error_code, None,
        "a DM from the linked seeded identity must not be refused: {reply:?}"
    );
    assert_eq!(
        reply.text, "echo: hello",
        "the fake LLM echoes; the turn ran to completion: {reply:?}"
    );
    // The vehicle did not namespace the identity (the coordinator did): the audit/identity row is channel:device-e2e / e2e-user.
    let provider = psql_scalar("SELECT provider FROM identity WHERE subject = 'e2e-user' AND provider = 'channel:device-e2e'")?;
    assert_eq!(provider.trim(), "channel:device-e2e");
    Ok(())
}

/// Task 1: a bound, granted, registered tool stays invisible on the attested channel until attested-ceiling is widened for it;
/// widening unverified-ceiling does NOT lift it (the two caps are independent); the operator step lifts it.
#[test]
fn attested_ceiling_gates_a_real_turn_until_widened_and_unverified_ceiling_is_independent(
) -> Result<()> {
    let env = device_env();
    let tool = grant_probe_tool(env, "cap")?;
    let call = |conv: &str| {
        env.say(
            "e2e-user",
            conv,
            &format!("CALL_TOOL:{}:{{\"path\":\"/get\"}}", tool.name),
        )
    };

    // Capped: bound to the user and the instance but in NEITHER ceiling role.
    let denied = call(&unique("conv-cap-1"))?;
    assert!(
        denied.text.contains("unknown tool") && denied.text.contains(&tool.name),
        "must be invisible: {denied:?}"
    );

    // Independence: widening the OTHER cap does not lift it.
    set_ceiling_role(
        env,
        "unverified-ceiling",
        &[&format!("tool:{}", tool.name)],
        &[],
    )?;
    let still = call(&unique("conv-cap-2"))?;
    assert!(
        still.text.contains("unknown tool"),
        "unverified-ceiling must not lift an attested channel: {still:?}"
    );

    // Positive control (the same call, minimally changed): the operator widens attested-ceiling.
    set_ceiling_role(
        env,
        "attested-ceiling",
        &[&format!("tool:{}", tool.name)],
        &[],
    )?;
    let allowed = call(&unique("conv-cap-3"))?;
    assert!(
        allowed.text.contains("tool result received:"),
        "must dispatch once attested-ceiling is widened: {allowed:?}"
    );
    Ok(())
}

/// Task 2: the capability (declared username+groups) receives `channel_verified: false` and `channel_trust: attested` and nothing
/// else on the attested channel (D4 suppression), as the seeded native identity.
#[test]
fn a_capability_on_an_attested_channel_sees_channel_trust_attested_and_no_user_attributes(
) -> Result<()> {
    let env = device_env();
    // The operator step for this channel: widen attested-ceiling for the capability (idempotent).
    set_ceiling_role(env, "attested-ceiling", &["capability:echo"], &[])?;
    let reply = env.say(
        "e2e-user",
        &unique("conv-claims"),
        "CALL_TOOL:echo__whoami:{}",
    )?;
    let claims = first_json_object(&reply.text)?;
    assert_eq!(
        claims,
        serde_json::json!({"channel_verified": false, "channel_trust": "attested"}),
        "exactly the two trust claims; username/groups were declared but must be suppressed: {}",
        reply.text
    );
    Ok(())
}

/// Task 3: through the vehicle, a LINKED sender is capped by attested-ceiling, an UNLINKED sender is anonymous, cancel works.
#[test]
fn a_linked_sender_is_capped_an_unlinked_one_is_anonymous_and_cancel_is_honoured() -> Result<()> {
    let env = device_env();
    let tool = grant_probe_tool(env, "plumb")?;
    set_ceiling_role(env, "attested-ceiling", &[&format!("tool:{}", tool.name)], &[])?;
    let call = format!("CALL_TOOL:{}:{{\"path\":\"/get\"}}", tool.name);
    // linked (the seeded e2e-user): the widened tool dispatches
    let linked = env.say("e2e-user", &unique("conv-plumb-1"), &call)?;
    assert!(linked.text.contains("tool result received:"), "{linked:?}");
    // unlinked (a fresh ACI): same call, anonymous, the tool is not even visible (needs the channel's anonymous quota bucket)
    let ghost = env.say("0b1c2d3e-0000-4000-8000-0000000000ee", &unique("conv-plumb-2"), &call)?;
    assert_eq!(ghost.error_code, None, "precondition: the anonymous turn ran (funded bucket), it was not refused: {ghost:?}");
    assert!(ghost.text.contains("unknown tool"), "an unlinked sender is anonymous: {ghost:?}");
    // cancel: honoured on this scheme -> `nothing_to_cancel`, never `cancel_not_supported`
    let after = env.vehicle.last_seq()?;
    let conv = unique("conv-plumb-3");
    let (s, b) = env.vehicle.post_inbound(&serde_json::json!({"native_identity": "e2e-user", "conversation_ref": conv, "control": "cancel", "kind": "direct", "message_id": unique("c")}))?;
    assert_eq!(s, 202, "{b}");
    let r = env.vehicle.wait_reply(&conv, after, std::time::Duration::from_secs(30))?;
    assert_eq!(r.error_code.as_deref(), Some("nothing_to_cancel"), "{r:?}");
    Ok(())
}

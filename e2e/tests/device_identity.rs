// e2e/tests/device_identity.rs
//
// G7 (docs/specs/2026-10-09-v2-device-bound-identity.md): device-bound channel identity, through the reference vehicle.
// Requires the cluster from `bash e2e/build-images.sh` + `kubectl --context kubeclaw-v2 apply -k e2e/manifests`; every test
// body starts with `device_env()`, whose precondition names that command when the cluster is stale. Serial: `--test-threads=1`
// (the tests share the global attested-ceiling role).
mod support;

use anyhow::{Context, Result};
use std::time::Duration;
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
        &[&format!("tool:{}", tool.name), PROBE_CREDENTIAL],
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
        &[&format!("tool:{}", tool.name), PROBE_CREDENTIAL],
        &[],
    )?;
    let allowed = call(&unique("conv-cap-3"))?;
    assert!(
        dispatched(&allowed.text),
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

/// The probe tool's credential (`grant_probe_tool` declares it): the attested cap applies to credentials too.
const PROBE_CREDENTIAL: &str = "credential:echo-passthrough";

/// The tool really ran: fake-llm renders refusals as tool results too, so "tool result received:" alone proves nothing.
fn dispatched(text: &str) -> bool {
    text.contains("tool result received:")
        && !text.contains("not permitted")
        && !text.contains("unknown tool")
}

/// An anonymous sender: the tool is invisible, or the anonymous principal is refused (no channel quota bucket).
fn anonymous_refusal(text: &str) -> bool {
    text.contains("unknown tool")
        || text.contains("not permitted: this identity has no access on this channel")
}

/// Task 3: through the vehicle, a LINKED sender is capped by attested-ceiling, an UNLINKED sender is anonymous, cancel works.
#[test]
fn a_linked_sender_is_capped_an_unlinked_one_is_anonymous_and_cancel_is_honoured() -> Result<()> {
    let env = device_env();
    let tool = grant_probe_tool(env, "plumb")?;
    set_ceiling_role(
        env,
        "attested-ceiling",
        &[&format!("tool:{}", tool.name), PROBE_CREDENTIAL],
        &[],
    )?;
    let call = format!("CALL_TOOL:{}:{{\"path\":\"/get\"}}", tool.name);
    // linked (the seeded e2e-user): the widened tool dispatches
    let linked = env.say("e2e-user", &unique("conv-plumb-1"), &call)?;
    assert!(dispatched(&linked.text), "{linked:?}");
    // unlinked (a fresh ACI): same call, anonymous, the tool is not even visible (needs the channel's anonymous quota bucket)
    let ghost = env.say(
        "0b1c2d3e-0000-4000-8000-0000000000ee",
        &unique("conv-plumb-2"),
        &call,
    )?;
    assert_eq!(
        ghost.error_code, None,
        "precondition: the anonymous turn ran (funded bucket), it was not refused: {ghost:?}"
    );
    assert!(
        anonymous_refusal(&ghost.text),
        "an unlinked sender is anonymous: {ghost:?}"
    );
    // cancel: honoured on this scheme -> `nothing_to_cancel`, never `cancel_not_supported`
    let after = env.vehicle.last_seq()?;
    let conv = unique("conv-plumb-3");
    let (s, b) = env.vehicle.post_inbound(&serde_json::json!({"native_identity": "e2e-user", "conversation_ref": conv, "control": "cancel", "kind": "direct", "message_id": unique("c")}))?;
    assert_eq!(s, 202, "{b}");
    let r = env
        .vehicle
        .wait_reply(&conv, after, std::time::Duration::from_secs(30))?;
    assert_eq!(r.error_code.as_deref(), Some("nothing_to_cancel"), "{r:?}");
    Ok(())
}

/// Task 5: a key-change event makes the next message anonymous (tool refused); the operator list shows it; a bulk clear recovers it.
/// Positive control: before the event the same call dispatches.
#[test]
fn a_key_change_event_makes_the_next_message_anonymous_and_clear_relink_recovers_it() -> Result<()>
{
    let env = device_env();
    let tool = grant_probe_tool(env, "kc")?;
    set_ceiling_role(
        env,
        "attested-ceiling",
        &[&format!("tool:{}", tool.name), PROBE_CREDENTIAL],
        &[],
    )?;
    let aci = fresh_aci();
    env.link_aci(&aci, Some("fp-1"))?;
    let call = format!("CALL_TOOL:{}:{{\"path\":\"/get\"}}", tool.name);
    let before = env.say_full(
        &aci,
        &unique("conv-kc-1"),
        "direct",
        &call,
        "fp-1",
        &unique("m"),
    )?;
    assert!(
        dispatched(&before.text),
        "control: linked and pinned, the tool dispatches: {before:?}"
    );
    assert_eq!(
        env.vehicle
            .post_identity_event(&aci, "key_changed", "fp-2")?,
        202
    );
    wait_until(
        "the identity to be flagged",
        Duration::from_secs(30),
        Duration::from_millis(500),
        || {
            Ok(env
                .admin_cli(&[
                    "identity",
                    "list",
                    "--needs-relink",
                    "--instance",
                    DEVICE_INSTANCE,
                ])?
                .contains(&aci)
                .then_some(()))
        },
        || "the identity is not in `identity list --needs-relink` yet".to_string(),
    )?;
    let after = env.say_full(
        &aci,
        &unique("conv-kc-2"),
        "direct",
        &call,
        "fp-1",
        &unique("m"),
    )?;
    assert!(
        anonymous_refusal(&after.text),
        "a flagged identity is anonymous: {after:?}"
    );
    let cleared = env.admin_cli(&[
        "identity",
        "clear-relink",
        "--instance",
        DEVICE_INSTANCE,
        "--native-identity",
        &aci,
    ])?;
    assert!(cleared.contains("cleared: 1"), "{cleared}");
    let recovered = env.say_full(
        &aci,
        &unique("conv-kc-3"),
        "direct",
        &call,
        "fp-1",
        &unique("m"),
    )?;
    assert!(
        dispatched(&recovered.text),
        "the fingerprint was kept, so the original key works again: {recovered:?}"
    );
    env.unlink_aci(&aci);
    Ok(())
}

/// Task 5: a message queued behind a long turn ends `identity_needs_relink` when its sender is flagged meanwhile; the running turn
/// still completes.
#[test]
fn a_queued_message_behind_a_long_turn_ends_coded_when_its_sender_is_flagged() -> Result<()> {
    let env = device_env();
    let tool = grant_probe_tool(env, "q")?;
    set_ceiling_role(
        env,
        "attested-ceiling",
        &[&format!("tool:{}", tool.name), PROBE_CREDENTIAL],
        &[],
    )?;
    let aci = fresh_aci();
    env.link_aci(&aci, Some("fp-q"))?;
    let conv = unique("conv-q");
    let after = env.vehicle.last_seq()?;
    let long = format!("CALL_TOOL:{}:{{\"path\":\"/delay/10\"}}", tool.name);
    for (text, key) in [(long.as_str(), unique("m1")), ("second", unique("m2"))] {
        let (s, b) = env.vehicle.post_inbound(&serde_json::json!({"native_identity": aci, "conversation_ref": conv, "text": text, "kind": "direct", "fingerprint": "fp-q", "message_id": key}))?;
        assert_eq!(s, 202, "{b}");
    }
    std::thread::sleep(Duration::from_secs(2)); // m2 is queued behind the 10 s tool
    assert_eq!(
        env.vehicle.post_identity_event(&aci, "key_changed", "")?,
        202
    );
    let replies = wait_until(
        "both replies",
        Duration::from_secs(120),
        Duration::from_secs(1),
        || {
            let (r, _) = env.vehicle.replies(after)?;
            Ok((r.iter().filter(|x| x.conversation_ref == conv).count() >= 2).then_some(r))
        },
        || "fewer than two replies on the conversation".to_string(),
    )?;
    let mine: Vec<_> = replies
        .iter()
        .filter(|r| r.conversation_ref == conv)
        .collect();
    assert!(
        mine.iter().any(|r| dispatched(&r.text)),
        "the RUNNING turn completed: {mine:?}"
    );
    assert!(
        mine.iter()
            .any(|r| r.error_code.as_deref() == Some("identity_needs_relink")),
        "the queued one ended coded: {mine:?}"
    );
    env.admin_cli(&[
        "identity",
        "clear-relink",
        "--instance",
        DEVICE_INSTANCE,
        "--native-identity",
        &aci,
    ])?;
    env.unlink_aci(&aci);
    Ok(())
}

/// Task 5 (S1): an event flood is bounded: events past the per-minute budget are dropped and the first drop is audited ONCE.
/// (The limiter is a fixed window shared with every earlier event of the run, so the test asserts on evidence of dropping, not on an
/// exact count: 40 sends exceed a 30 budget unless the window rolls mid-flood, which the drop audit then still evidences.)
#[test]
fn an_event_flood_is_bounded_and_the_first_drop_is_audited() -> Result<()> {
    let env = device_env();
    let acis: Vec<String> = (0..40).map(|_| fresh_aci()).collect();
    for a in &acis {
        env.link_aci(a, None)?;
    }
    // Start on a fresh 60 s limiter window: the window is shared with every earlier event of the run (and a previous flood's
    // "already reported" flag lives in it), so wait it out, then send the 40 events back to back.
    std::thread::sleep(Duration::from_secs(61));
    let dropped_before: i64 = psql_scalar("SELECT count(*) FROM authz_audit WHERE resource = 'identity:key' AND reason = 'event_rate_limited'")?.trim().parse()?;
    for a in &acis {
        assert_eq!(env.vehicle.post_identity_event(a, "key_changed", "")?, 202);
    }
    std::thread::sleep(Duration::from_secs(5));
    let listed = env.admin_cli(&[
        "identity",
        "list",
        "--needs-relink",
        "--instance",
        DEVICE_INSTANCE,
    ])?;
    let flagged = acis.iter().filter(|a| listed.contains(a.as_str())).count();
    let dropped_after: i64 = psql_scalar("SELECT count(*) FROM authz_audit WHERE resource = 'identity:key' AND reason = 'event_rate_limited'")?.trim().parse()?;
    assert!(
        flagged > 0,
        "control: events inside the budget were applied: flagged {flagged}"
    );
    assert!(
        flagged < 40 || dropped_after > dropped_before,
        "events past the budget were dropped: flagged {flagged}"
    );
    assert!(
        dropped_after > dropped_before,
        "the first drop of the window is audited as event_rate_limited"
    );
    env.admin_cli(&["identity", "clear-relink", "--instance", DEVICE_INSTANCE])?;
    for a in &acis {
        env.unlink_aci(a);
    }
    Ok(())
}

/// Task 6: request a code on the verified web channel (a user with identity:link), send it from the vehicle's declared DM identity,
/// confirm, and the device is linked to that principal: before linking the vehicle identity is anonymous (the echo capability is not
/// even visible); after, the capability answers and reports the attested trust level.
#[test]
fn a_link_code_requested_on_a_verified_channel_links_the_vehicle_identity_after_consent(
) -> Result<()> {
    let env = device_env();
    set_ceiling_role(env, "attested-ceiling", &["capability:echo"], &[])?; // the operator step (idempotent)
                                                                           // The strong side: an OIDC web session whose principal may request codes and holds capability:echo (the observable that proves WHO
                                                                           // the device resolves to). The guard deletes this run's link codes (the hourly issuance cap counts retained rows).
    let (session, principal_id, _codes) = oidc_web_requester(&[
        "tool:kubeclaw/link_device",
        "identity:link",
        "capability:echo",
    ])?;
    let aci = fresh_aci();
    let reply = session.say(&format!("CALL_TOOL:kubeclaw/link_device:{{\"channel_instance\":\"{DEVICE_INSTANCE}\",\"native_identity\":\"{aci}\"}}"), &unique("lc-req"))?;
    let code = code_in(&reply)?;
    let probe = "CALL_TOOL:echo__whoami:{}";
    // --- before redemption: anonymous => the capability is not visible ---
    let anon = env.say_full(
        &aci,
        &unique("conv-lc-0"),
        "direct",
        probe,
        "fp-lc",
        &unique("m"),
    )?;
    assert!(
        anonymous_refusal(&anon.text),
        "unlinked: anonymous: {anon:?}"
    );
    // --- a shape-matching message that matches nothing: SILENT and consumes nothing (the real code works right after) ---
    let conv = unique("conv-lc-1");
    let after = env.vehicle.last_seq()?;
    env.vehicle.post_inbound(&serde_json::json!({"native_identity": aci, "conversation_ref": conv, "text": "LINK-0000-0000-0000", "kind": "direct", "message_id": unique("junk")}))?;
    env.vehicle
        .assert_no_reply(&conv, after, Duration::from_secs(3))?;
    // --- DM redemption: the prompt names the account, nothing is linked yet, then YES links ---
    let prompt = env.say_full(&aci, &conv, "direct", &code, "fp-lc", &unique("m"))?;
    assert!(
        prompt
            .text
            .starts_with("This will link this device to account ")
            && prompt
                .text
                .ends_with("Reply YES within 2 minutes to confirm."),
        "{prompt:?}"
    );
    assert!(
        !prompt.text.contains(&code[5..]),
        "the prompt does not echo the code"
    );
    let still = env.say_full(
        &aci,
        &unique("conv-lc-2"),
        "direct",
        probe,
        "fp-lc",
        &unique("m"),
    )?;
    assert!(
        anonymous_refusal(&still.text),
        "nothing links before YES: {still:?}"
    );
    let linked = env.say_full(&aci, &conv, "direct", "YES", "fp-lc", &unique("m"))?;
    assert_eq!(linked.text, "This account is now linked.");
    let owner = psql_scalar(&format!("SELECT user_id::text FROM identity WHERE provider = 'channel:{DEVICE_INSTANCE}' AND subject = '{aci}'"))?;
    assert_eq!(
        owner.trim(),
        principal_id,
        "the device is linked to the principal that requested the code"
    );
    let capped = env.say_full(
        &aci,
        &unique("conv-lc-3"),
        "direct",
        probe,
        "fp-lc",
        &unique("m"),
    )?;
    assert_eq!(first_json_object(&capped.text)?, serde_json::json!({"channel_verified": false, "channel_trust": "attested"}),
        "linked: the OIDC principal's capability:echo grant now applies, capped by attested-ceiling: {capped:?}");
    env.unlink_aci(&aci);
    Ok(())
}

/// The tool result reaches the reply as compact JSON after "tool result received: " (fake-llm), so parse it; do not split on whitespace.
fn code_in(reply: &str) -> Result<String> {
    let v = first_json_object(reply)?;
    v["code"]
        .as_str()
        .map(str::to_string)
        .with_context(|| format!("the tool result carried no code: {reply}"))
}

/// Task 6: the group variant burns the code; an UNSPECIFIED-kind send cannot redeem either.
#[test]
fn a_link_code_sent_in_a_group_or_with_an_unspecified_kind_is_burned() -> Result<()> {
    let env = device_env();
    let (session, _principal_id, _codes) =
        oidc_web_requester(&["tool:kubeclaw/link_device", "identity:link"])?;
    let request = |aci: &str| -> Result<String> {
        let r = session.say(&format!("CALL_TOOL:kubeclaw/link_device:{{\"channel_instance\":\"{DEVICE_INSTANCE}\",\"native_identity\":\"{aci}\"}}"), &unique("lcg-req"))?;
        code_in(&r)
    };
    for kind in ["group", "unspecified"] {
        let aci = fresh_aci();
        let code = request(&aci)?;
        let burned = env.say_full(&aci, &unique("conv-lcg"), kind, &code, "fp", &unique("m"))?;
        assert_eq!(
            burned.error_code.as_deref(),
            Some("link_code_burned"),
            "{kind}: {burned:?}"
        );
        // Burned for good: the same code from a DM now matches nothing (silent). The positive control is the fresh code below.
        let conv = unique("conv-lcg-dm");
        let after = env.vehicle.last_seq()?;
        env.vehicle.post_inbound(&serde_json::json!({"native_identity": aci, "conversation_ref": conv, "text": code, "kind": "direct", "message_id": unique("m")}))?;
        env.vehicle
            .assert_no_reply(&conv, after, Duration::from_secs(3))?;
        let fresh = request(&aci)?;
        let prompt = env.say_full(
            &aci,
            &unique("conv-lcg-ok"),
            "direct",
            &fresh,
            "fp",
            &unique("m"),
        )?;
        assert!(
            prompt.text.starts_with("This will link"),
            "control: a fresh code in a DM is accepted: {prompt:?}"
        );
    }
    Ok(())
}

/// Task 7: through the vehicle, GROUP vs DIRECT on the attested instance. Positive control: the DM from the same identity works.
#[test]
fn a_group_message_on_the_attested_instance_is_refused_and_a_dm_from_the_same_identity_is_not(
) -> Result<()> {
    let env = device_env();
    let group = env.say_full(
        "e2e-user",
        &unique("conv-grp"),
        "group",
        "hello group",
        "",
        &unique("m"),
    )?;
    assert_eq!(
        group.error_code.as_deref(),
        Some("group_tools_disabled"),
        "{group:?}"
    );
    let unspecified = env.say_full(
        "e2e-user",
        &unique("conv-unspec"),
        "unspecified",
        "hello",
        "",
        &unique("m"),
    )?;
    assert_eq!(
        unspecified.error_code.as_deref(),
        Some("group_tools_disabled"),
        "an adapter that never sets the kind is refused (fail closed): {unspecified:?}"
    );
    let dm = env.say_full(
        "e2e-user",
        &unique("conv-dm"),
        "direct",
        "hello dm",
        "",
        &unique("m"),
    )?;
    assert_eq!(
        (dm.error_code, dm.text.as_str()),
        (None, "echo: hello dm"),
        "control"
    );
    Ok(())
}

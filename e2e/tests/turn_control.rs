// e2e/tests/turn_control.rs
//
// G5a (docs/specs/2026-10-05-v2-turn-control.md §12.3): cancel a long tool turn through the real
// `reference/channel-http` adapter, prove two rapid messages run in order, prove another identity's
// cancel is refused, then drive the operator verbs through the real `kubeclaw-admin`.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` and `--test-threads=1`.
mod support;

use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use support::*;

const USER: &str = "turn-ctl-user";
/// The channel-native identity the fixture links to `USER` (fixed by `seed-e2e-fixture`).
const NATIVE_USER: &str = "e2e-user";
/// An identity nobody linked: it resolves to the anonymous principal, never the owner.
const STRANGER: &str = "e2e-stranger";
const CHANNEL: &str = "turn-ctl-http";
const ADMIN: &str = "turn-ctl-admin";
const ADMIN_PW: &str = "turn-ctl-admin-password-1";
/// go-httpbin's `/delay/N` caps at 10 s: long enough to cancel mid-tool, short enough to finish.
const LONG_TOOL: &str = "CALL_TOOL:http_get:{\"path\":\"/delay/10\"}";

struct Env {
    adapter: ChannelHttpProcess,
    _coord_pf: PortForward,
}

fn env() -> Result<Env> {
    let credential = seed_e2e_fixture(
        CHANNEL,
        USER,
        &["http_get"],
        &[("http_get", "tool-http-get:e2e", "echo-passthrough")],
    )?;
    let credential_file = write_temp_credential("turn-ctl", &credential);
    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start(
        &binary,
        &format!("http://127.0.0.1:{}", coord_pf.local_port),
        CHANNEL,
        &credential_file,
    )?;
    Ok(Env {
        adapter,
        _coord_pf: coord_pf,
    })
}

/// Waits (bounded) until a tool Job exists that is NOT in `baseline` (tracked by name, never by count:
/// an unrelated Job finishing or being reaped cannot mask or fake the new one) and returns its name:
/// the turn is now blocked inside its tool.
fn wait_for_new_job(baseline: &[String], budget: Duration) -> Result<String> {
    let last = std::cell::RefCell::new(Vec::new());
    wait_until(
        "a new tool Job appearing (the turn never reached its tool)",
        budget,
        Duration::from_millis(500),
        || {
            let now = job_names()?;
            let new = now.iter().find(|n| !baseline.contains(n)).cloned();
            *last.borrow_mut() = now;
            Ok(new)
        },
        || format!("jobs {:?}, baseline {baseline:?}", last.borrow()),
    )
}

/// Every live turn, as the coordinator the admin port-forward reaches lists it. With several coordinators (active mode) each one lists
/// the live turns of all of them, so any one will do (HA R11 P2).
fn live_turns(admin: &AdminSession) -> Result<Vec<serde_json::Value>> {
    let listed = admin.json(&["turn", "list"])?;
    listed.as_array().cloned().with_context(|| format!("turn list is not an array: {listed}"))
}

/// Waits (bounded) until EACH coordinator lists exactly `n` QUEUED turns for `conv`, and they are the same turns (the arrival order of
/// the messages is observed, not assumed). Every replica answers the whole cluster's list (HA R11 P2), so one replica listing none and
/// another listing all of them does not pass.
fn wait_for_queued(admin: &AdminSession, conv: &str, n: usize, budget: Duration) -> Result<()> {
    let replicas = coordinator_pods()?.len();
    let last = std::cell::RefCell::new(String::new());
    wait_until(
        &format!("every coordinator ({replicas}) listing the same {n} queued turn(s) for {conv}"),
        budget,
        Duration::from_millis(300),
        || {
            let lists = admin_list_per_coordinator(&admin.token, "/admin/turns?limit=200")?;
            *last.borrow_mut() = format!("{lists:?}");
            let queued_ids: Vec<std::collections::BTreeSet<String>> = lists
                .iter()
                .map(|(_, items)| {
                    items
                        .iter()
                        .filter(|t| t["conversation_ref"] == conv && t["status"] == "queued")
                        .filter_map(|t| t["id"].as_str().map(str::to_string))
                        .collect()
                })
                .collect();
            let same = queued_ids.windows(2).all(|w| w[0] == w[1]);
            Ok((same && queued_ids.iter().all(|ids| ids.len() == n)).then_some(()))
        },
        || last.borrow().clone(),
    )
}

fn join_text(h: std::thread::JoinHandle<Result<String>>) -> Result<String> {
    h.join()
        .map_err(|_| anyhow!("the background message thread panicked"))?
}

#[test]
fn a_cancelled_tool_turn_ends_turn_cancelled_reaps_its_job_and_the_conversation_still_works(
) -> Result<()> {
    let _ring = shared_ring();
    let env = env()?;
    turn_control_configured(&admin_session(ADMIN, ADMIN_PW)?)?;
    let conv = unique("conv-cancel");
    let before = job_names()?;

    let turn = env
        .adapter
        .say_in_background(NATIVE_USER, &conv, LONG_TOOL, &unique("k-long"));
    let job = wait_for_new_job(&before, Duration::from_secs(90))?;
    let reply = env.adapter.cancel(NATIVE_USER, &conv)?;
    assert_eq!(
        reply["cancelled"], true,
        "the owner's cancel is acked: {reply}"
    );
    assert_eq!(reply["text"], "cancelled");

    let text = join_text(turn)?;
    assert!(
        text.contains("turn_cancelled"),
        "the cancelled turn's own stream ends turn_cancelled: {text}"
    );
    // THAT Job is reaped (bounded poll of an external system), by name.
    wait_until(
        &format!("the cancelled turn's tool Job {job} being reaped"),
        Duration::from_secs(60),
        Duration::from_millis(500),
        || Ok((!job_names()?.contains(&job)).then_some(())),
        || format!("jobs {:?}", job_names().unwrap_or_default()),
    )?;
    // The history is not wedged: a follow-up message completes.
    let follow = env
        .adapter
        .say(NATIVE_USER, &conv, "hello again", &unique("k-follow"))?;
    assert!(
        !follow.is_empty() && !follow.contains("turn_error"),
        "{follow}"
    );

    // Positive control: the identical long tool turn WITHOUT a cancel completes with its tool result.
    let ok = env.adapter.say(
        NATIVE_USER,
        &unique("conv-nocancel"),
        LONG_TOOL,
        &unique("k-ctl"),
    )?;
    assert!(
        ok.contains("tool result"),
        "an uncancelled long turn completes: {ok}"
    );
    Ok(())
}

/// A turn whose model answers every round trip with another tool call stops at the limit of 25 model and tool round trips and ends with
/// its own code and the fixed message, not the generic turn error. Positive control: a one-call turn on the same adapter ends without reaching the limit.
#[test]
fn a_turn_at_the_round_trip_limit_ends_turn_round_trip_limit() -> Result<()> {
    let _ring = shared_ring();
    let env = env()?;
    turn_control_configured(&admin_session(ADMIN, ADMIN_PW)?)?;

    let ok = env.adapter.say(
        NATIVE_USER,
        &unique("conv-one-call"),
        "CALL_TOOL:echo__echo:{\"text\":\"x\"}",
        &unique("k-one"),
    )?;
    assert!(
        !ok.contains("turn_round_trip_limit"),
        "a one-call turn does not reach the limit: {ok}"
    );
    assert!(
        !ok.contains("turn_error"),
        "a one-call turn does not end in the generic turn error: {ok}"
    );

    let text = env.adapter.say(
        NATIVE_USER,
        &unique("conv-loop"),
        "LOOP_CALL_TOOL:echo__echo:{\"text\":\"x\"}",
        &unique("k-loop"),
    )?;
    assert!(
        text.contains("turn_round_trip_limit"),
        "the looping turn ends turn_round_trip_limit: {text}"
    );
    assert!(
        text.contains("this turn stopped at its limit of 25 model and tool round trips"),
        "the End carries the fixed message: {text}"
    );
    Ok(())
}

#[test]
fn rapid_messages_in_one_conversation_run_in_arrival_order_while_another_conversation_is_not_blocked(
) -> Result<()> {
    let _ring = shared_ring();
    let env = env()?;
    let admin = admin_session(ADMIN, ADMIN_PW)?;
    turn_control_configured(&admin)?;
    let conv = unique("conv-order");
    let other = unique("conv-order-other");
    let before = job_names()?;

    // A runs a long tool. B and C are posted strictly in that order, each only after the coordinator
    // lists the previous one QUEUED, so the arrival order is observed, not assumed.
    let a = env
        .adapter
        .say_in_background(NATIVE_USER, &conv, LONG_TOOL, &unique("k-a"));
    wait_for_new_job(&before, Duration::from_secs(90))?; // A is running (blocked in its tool)
    let b = env
        .adapter
        .say_in_background(NATIVE_USER, &conv, "message B", &unique("k-b"));
    wait_for_queued(&admin, &conv, 1, Duration::from_secs(60))?;
    let c = env
        .adapter
        .say_in_background(NATIVE_USER, &conv, "message C", &unique("k-c"));
    wait_for_queued(&admin, &conv, 2, Duration::from_secs(60))?;

    // Positive control: another conversation of the same channel completes while A is still running.
    let o = env.adapter.say(
        NATIVE_USER,
        &other,
        "hello from another conversation",
        &unique("k-o"),
    )?;
    assert!(!o.is_empty() && !o.contains("turn_error"), "{o}");
    assert!(
        !a.is_finished(),
        "A's 10 s tool was still running when the other conversation finished (if not, the cluster is too slow for this test)"
    );

    let a_text = join_text(a)?;
    let b_text = join_text(b)?;
    let c_text = join_text(c)?;
    assert!(a_text.contains("tool result"), "{a_text}");
    for t in [&b_text, &c_text] {
        assert!(!t.is_empty() && !t.contains("turn_error"), "{t}");
    }
    let history = |expr: &str| {
        psql_scalar(&format!(
            "SELECT {expr} FROM message m JOIN conversation c ON c.id = m.conversation_id \
             WHERE c.channel_instance_id = '{CHANNEL}' AND c.conversation_ref = '{conv}'"
        ))
    };
    assert_eq!(
        history("string_agg(m.role, ',' ORDER BY m.id)")?,
        "user,assistant,tool,assistant,user,assistant,user,assistant",
        "B's and C's rows follow ALL of A's, and C's follow B's: never interleaved"
    );
    assert_eq!(
        history(
            "string_agg(m.content #>> '{}', '|' ORDER BY m.id) FILTER (WHERE m.role = 'user')"
        )?,
        format!("{LONG_TOOL}|message B|message C"),
        "the user messages reached the history in arrival order"
    );
    Ok(())
}

#[test]
fn another_identitys_cancel_is_refused_the_running_turn_survives_and_then_the_owner_cancels(
) -> Result<()> {
    let _ring = shared_ring();
    let env = env()?;
    let admin = admin_session(ADMIN, ADMIN_PW)?;
    turn_control_configured(&admin)?;
    let conv = unique("conv-stranger");
    let before = job_names()?;

    let turn = env
        .adapter
        .say_in_background(NATIVE_USER, &conv, LONG_TOOL, &unique("k-s"));
    wait_for_new_job(&before, Duration::from_secs(90))?;
    let refused = env.adapter.cancel(STRANGER, &conv)?;
    assert_eq!(refused["cancelled"], false, "{refused}");
    assert!(
        refused["error"]
            .as_str()
            .unwrap_or_default()
            .contains("nothing_to_cancel"),
        "{refused}"
    );
    // The turn survived: the coordinator still lists it running and NOT cancelling.
    let listed = live_turns(&admin)?;
    let row = listed
        .iter()
        .find(|t| t["conversation_ref"] == conv.as_str())
        .with_context(|| {
            format!("the owner's turn disappeared after a stranger's cancel: {listed:?}")
        })?;
    assert_eq!(row["status"], "running");
    assert_eq!(row["cancelling"], false);

    // Positive control: the OWNER's cancel of the same turn works.
    let reply = env.adapter.cancel(NATIVE_USER, &conv)?;
    assert_eq!(reply["cancelled"], true, "{reply}");
    let text = join_text(turn)?;
    assert!(text.contains("turn_cancelled"), "{text}");
    Ok(())
}

#[test]
fn the_operator_can_list_and_cancel_a_running_turn() -> Result<()> {
    let _ring = shared_ring();
    let env = env()?;
    let admin = admin_session(ADMIN, ADMIN_PW)?;
    turn_control_configured(&admin)?;
    let conv = unique("conv-operator");
    let before = job_names()?;

    let turn = env
        .adapter
        .say_in_background(NATIVE_USER, &conv, LONG_TOOL, &unique("k-op"));
    wait_for_new_job(&before, Duration::from_secs(90))?;
    let listed = live_turns(&admin)?;
    let row = listed
        .iter()
        .find(|t| t["conversation_ref"] == conv.as_str())
        .with_context(|| format!("the running turn is not listed: {listed:?}"))?;
    assert_eq!(row["status"], "running");
    let id = row["id"].as_str().context("turn id")?.to_string();

    let audit_count = || {
        psql_scalar(&format!(
            "SELECT count(*) FROM authz_audit WHERE resource = 'turn:{id}' AND verb = 'admin'"
        ))
    };
    // Positive control for the wait below: no audit row exists before the cancel.
    assert_eq!(audit_count()?, "0");

    let cancelled = admin.json(&["turn", "cancel", &id])?;
    assert_eq!((cancelled["status"].as_str(), cancelled["cancelling"].as_bool()), (Some("running"), Some(true)), "{cancelled}");
    let text = join_text(turn)?;
    assert!(text.contains("turn_cancelled"), "{text}");
    // The turn's End is sent BEFORE its cancel audit row is written (cleanup order), so wait for the
    // row (bounded) instead of reading once right after the End.
    wait_until(
        &format!(
            "the operator's cancel producing its authz_audit row (resource turn:{id}, verb admin)"
        ),
        Duration::from_secs(30),
        Duration::from_millis(300),
        || Ok((audit_count()? == "1").then_some(())),
        || format!("count = {:?}", audit_count()),
    )?;
    Ok(())
}

/// #14: replies are bound to their requests by `idempotency_key` (OutboundStart echoes it), so two users'
/// concurrent requests each get their own reply even though they finish out of order: B's quick reply arrives
/// while A's long tool turn is still running, and neither body carries the other's text.
#[test]
fn two_concurrent_users_replies_are_delivered_to_the_right_requests() -> Result<()> {
    let _ring = shared_ring();
    let env = env()?;
    // B (STRANGER) is an unlinked identity -> the anonymous principal, which quota fails closed for unless the
    // channel has a funded anonymous llm_turn bucket (same seeding as support/device.rs).
    psql_scalar(&format!("DELETE FROM quota_bucket WHERE channel_instance_id = '{CHANNEL}' AND principal IS NULL"))?;
    psql_scalar(&format!("INSERT INTO quota_bucket (principal, channel_instance_id, kind, tokens, capacity, refill_per_second, updated_at) VALUES (NULL, '{CHANNEL}', 'llm_turn', 1000.0, 1000.0, 10.0, now())"))?;
    let admin = admin_session(ADMIN, ADMIN_PW)?;
    turn_control_configured(&admin)?;
    let conv_a = unique("conv-corr-a");
    let conv_b = unique("conv-corr-b");
    let before = job_names()?;

    let a = env
        .adapter
        .say_in_background(NATIVE_USER, &conv_a, LONG_TOOL, &unique("k-ca"));
    wait_for_new_job(&before, Duration::from_secs(90))?; // A is running, blocked in its tool
    let b_text = unique("beta");
    let b = env.adapter.say(
        STRANGER,
        &conv_b,
        &format!("hello {b_text}"),
        &unique("k-cb"),
    )?;
    assert!(
        !a.is_finished(),
        "A's 10 s tool was still running when B finished (if not, the cluster is too slow for this test)"
    );
    assert!(
        b.contains(&b_text),
        "B's reply must answer B's own message, not A's: {b}"
    );
    assert!(!b.contains("tool result"), "B received A's reply: {b}");

    let a_text = join_text(a)?;
    assert!(a_text.contains("tool result"), "{a_text}");
    assert!(!a_text.contains(&b_text), "A received B's reply: {a_text}");
    Ok(())
}

/// #66: the idempotency key is scoped by conversation. The same key sent in two conversations is two
/// messages and each is answered with its own reply; the same key resent in the same conversation is a
/// duplicate (the reference adapter replays the first reply and sends no second Inbound).
#[test]
fn the_same_idempotency_key_in_two_conversations_is_answered_in_both() -> Result<()> {
    let _ring = shared_ring();
    let env = env()?;
    let admin = admin_session(ADMIN, ADMIN_PW)?;
    turn_control_configured(&admin)?;
    let key = unique("k-shared");
    let (conv_a, conv_b) = (unique("conv-key-a"), unique("conv-key-b"));
    let (tok_a, tok_b) = (unique("alpha"), unique("beta"));

    let a = env
        .adapter
        .say(NATIVE_USER, &conv_a, &format!("hello {tok_a}"), &key)?;
    assert!(a.contains(&tok_a), "conversation A is answered: {a}");
    let b = env
        .adapter
        .say(NATIVE_USER, &conv_b, &format!("hello {tok_b}"), &key)?;
    assert!(
        b.contains(&tok_b) && !b.contains(&tok_a),
        "the same key in conversation B must run its own turn, not replay A's reply: {b}"
    );
    let again = env
        .adapter
        .say(NATIVE_USER, &conv_a, &format!("hello {tok_a}"), &key)?;
    assert_eq!(again, a, "a resend in the same conversation is a duplicate");
    Ok(())
}

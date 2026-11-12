// e2e/tests/channel_limits.rs
//
// #68: an Inbound whose text is over the coordinator's 256 KiB limit is answered with the coded
// `message_too_large` refusal (rendered by the reference adapter as the reply text), and the next
// normal message in the same conversation still works. The reference adapter's own advisory
// `max_message_bytes` (64 KiB default) is raised for this test's adapter so the message reaches the
// coordinator at all.
//
// `OutboundEnd.conversation_ref` (#58) is NOT visible through the http adapter (it renders only the text),
// so it is covered at the integration level in crates/coordinator/tests/channel_limits.rs.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh`; run with `--test-threads=1`.
mod support;

use anyhow::Result;
use support::*;

#[test]
fn a_message_over_256_kib_is_refused_with_a_code_and_the_next_message_works() -> Result<()> {
    ensure_control_plane()?;
    let _ring = shared_ring();
    // seed_e2e_fixture links exactly one native identity, fixed to "e2e-user" (the principal username is
    // only the user row's name), so every message must be sent as "e2e-user" or it resolves to anonymous.
    let credential = seed_e2e_fixture(
        "http-e2e-limits",
        "limits-user",
        &["http_get"],
        &[("http_get", "tool-http-get:e2e", "echo-passthrough")],
    )?;
    let credential_file = write_temp_credential("limits", &credential);
    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start_with_env(
        &binary,
        &format!("http://127.0.0.1:{}", coord_pf.local_port),
        "http-e2e-limits",
        &credential_file,
        &[("KUBECLAW_MAX_MESSAGE_BYTES", "400000")],
    )?;

    let conversation = unique("conv-limits");
    let big = "a".repeat(262_145);
    let refused = adapter.say("e2e-user", &conversation, &big, &unique("k-big"))?;
    assert!(
        refused.contains("message_too_large"),
        "an oversized message must get the coded refusal, got: {refused}"
    );

    let token = unique("ok");
    let reply = adapter.say(
        "e2e-user",
        &conversation,
        &format!("hello {token}"),
        &unique("k-ok"),
    )?;
    assert!(
        reply.contains(&token),
        "the next normal message in the conversation is answered: {reply}"
    );
    Ok(())
}

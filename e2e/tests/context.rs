// e2e/tests/context.rs
//
// Task 6: proves inline compaction (the coordinator compacting a long
// conversation into a persisted `conversation_summary` row before its next
// LLM call) end to end through the real stack: channel-http adapter ->
// coordinator -> broker -> fake-llm. Same shared-cluster / OnceLock /
// broker_and_coordinator() pattern as turn.rs, and must run with
// `--test-threads=1` for the same reason (see turn.rs's own header).
mod support;

use std::io::Write;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Context, Result};
use kubeclaw_broker::KeyRing;

use support::*;

fn broker_and_coordinator() -> &'static KeyRing {
    static KEYRING: OnceLock<KeyRing> = OnceLock::new();
    KEYRING.get_or_init(|| {
        adopt_or_bring_up().map(|(ring, _)| ring)
            .expect("failed to seed the shared signing key and bring up broker + coordinator")
    })
}

fn write_credential_file(name: &str, credential: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!(
        "kubeclaw-e2e-context-credential-{name}-{}",
        std::process::id()
    ));
    let mut f = std::fs::File::create(&path).expect("failed to create credential temp file");
    f.write_all(credential.as_bytes())
        .expect("failed to write channel credential to temp file");
    path
}

#[test]
fn a_live_conversation_compacts_and_keeps_its_summary() -> Result<()> {
    let _ring = broker_and_coordinator();

    // The e2e Postgres persists across runs and `conversation_ref` is the
    // stable dedup key the coordinator keys a conversation's row on, so a
    // fixed literal here would silently accumulate messages/summaries
    // across repeated runs: the "before padding" RECALL control would fail
    // from the second run on (load_context injects the LATEST summary on
    // every later turn, so RECALL would return the framed summary instead
    // of the raw first message), and the `conversation_summary >= 1` count
    // would trivially pass off a stale row even if compaction were broken
    // in this run. A unique ref per invocation makes every run start from
    // zero messages/summaries for its own conversation, the same guarantee
    // a fresh cluster would give for free. Idempotency keys carry the same
    // suffix for the same reason: reused keys across runs risk the adapter
    // or coordinator treating a rerun as a duplicate of a prior run's turn.
    let run_id = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock before UNIX_EPOCH")
            .as_millis()
    );
    let conversation_ref = format!("conv-context-{run_id}");

    let credential = seed_e2e_fixture("http-e2e-context", "context-user", &[], &[])?;
    let credential_file = write_credential_file("context", &credential);

    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let coordinator_addr = format!("http://127.0.0.1:{}", coord_pf.local_port);
    let adapter = ChannelHttpProcess::start(
        &binary,
        &coordinator_addr,
        "http-e2e-context",
        &credential_file,
    )?;

    let client = reqwest::blocking::Client::new();
    let send = |text: &str, idempotency_key: &str| -> Result<String> {
        let resp = client
            .post(format!("http://{}/message", adapter.http_addr))
            .json(&serde_json::json!({
                "user": "e2e-user",
                "conversation": conversation_ref,
                "text": text,
                "idempotency_key": format!("{idempotency_key}-{run_id}")
            }))
            .timeout(Duration::from_secs(60))
            .send()
            .context("POST /message failed")?;
        assert!(
            resp.status().is_success(),
            "channel-http returned {}",
            resp.status()
        );
        let body = resp.text().context("reading SSE body")?;
        let events = parse_sse_events(&body);
        let done = events.last().unwrap_or_else(|| {
            panic!(
                "no SSE events at all - the coordinator link or the turn itself \
                 never produced anything: {body}"
            )
        });
        assert_eq!(
            done["done"], true,
            "final rendered event wasn't done:true: {events:#?}"
        );
        Ok(done["text"].as_str().unwrap_or_default().to_string())
    };

    send("hello first", "ctx-1")?;

    // Control: before any padding pushes the conversation over the
    // compaction threshold, RECALL still gets the full text of message[0]
    // verbatim (T4's rule) - proves RECALL and this harness both work
    // before blaming compaction for anything that follows.
    let r = send("RECALL", "ctx-2")?;
    assert_eq!(
        r, "hello first",
        "RECALL before any padding should still return the original first message verbatim"
    );

    // PAD_TOKENS:200000 pushes the reported input_tokens for this turn's
    // assistant row past 0.75 * KUBECLAW_CONTEXT_WINDOW_TOKENS (default
    // 200000, so the threshold is 150000) - compaction happens before the
    // NEXT LLM call, not this one.
    send("PAD_TOKENS:200000 padded", "ctx-3")?;

    // Compaction runs inline before this turn's main LLM call.
    send("second", "ctx-4")?;

    let r = send("RECALL", "ctx-5")?;
    assert!(
        r.starts_with("[Automatic summary of earlier conversation"),
        "expected RECALL to return the framed summary once compaction has run, got: {r:?}"
    );
    assert!(
        r.contains("hello first"),
        "expected the persisted summary to still carry the original first message's content, got: {r:?}"
    );

    let summary_count = psql_scalar(&format!(
        "SELECT count(*) FROM conversation_summary s \
         JOIN conversation c ON c.id = s.conversation_id \
         WHERE c.conversation_ref = '{conversation_ref}'"
    ))?;
    assert!(
        summary_count.parse::<i64>().unwrap_or(0) >= 1,
        "expected at least one conversation_summary row for {conversation_ref}, got count={summary_count}"
    );

    // Compaction summarizes, it does not delete - the original user message
    // is still present in `message` for this conversation. Scoped to
    // `role = 'user'` with an EXACT content match (not `LIKE
    // '%hello first%'`): the assistant's own RECALL reply in step 5 also
    // contains the literal substring "hello first" (that's the whole point
    // of the summary-content assertion above), so a substring match here
    // would be satisfied by that assistant row even if the original user
    // message had been deleted - this must only match the original turn.
    // A user row's `content` is a bare JSON string ("hello first"), not the
    // `[{"type":"text","text":"..."}]` array shape assistant rows use, so
    // `#>> '{}'` (extract the top-level scalar as text) is the right
    // accessor here, not `->0->>'text'`.
    let original_message_count = psql_scalar(&format!(
        "SELECT count(*) FROM message m \
         JOIN conversation c ON c.id = m.conversation_id \
         WHERE c.conversation_ref = '{conversation_ref}' \
           AND m.role = 'user' \
           AND m.content #>> '{{}}' = 'hello first'"
    ))?;
    assert!(
        original_message_count.parse::<i64>().unwrap_or(0) >= 1,
        "expected the original 'hello first' user message to still be present in `message`, got count={original_message_count}"
    );

    Ok(())
}

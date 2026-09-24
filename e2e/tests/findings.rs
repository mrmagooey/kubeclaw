// e2e/tests/findings.rs
//
// M2d part 2 (docs/specs/2026-09-24-v2-m2d-findings.md): proves
// kubeclaw/read_message end to end through the real stack -- channel-http
// adapter -> coordinator -> broker -> fake-llm -- including retrieval
// after the retaining row has been folded into a compaction summary. Same
// shared-cluster / OnceLock / broker_and_coordinator() pattern as
// context.rs, and must run with `--test-threads=1` for the same reason.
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
        bring_up_broker_and_coordinator()
            .expect("failed to seed the shared signing key and bring up broker + coordinator")
    })
}

fn write_credential_file(name: &str, credential: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!(
        "kubeclaw-e2e-findings-credential-{name}-{}",
        std::process::id()
    ));
    let mut f = std::fs::File::create(&path).expect("failed to create credential temp file");
    f.write_all(credential.as_bytes())
        .expect("failed to write channel credential to temp file");
    path
}

/// A marker's `"...full content retained as message <id> ..."` id.
fn extract_retained_id(text: &str) -> i64 {
    let marker = "full content retained as message ";
    let start = text
        .find(marker)
        .unwrap_or_else(|| panic!("expected a render marker in: {text}"))
        + marker.len();
    let rest = &text[start..];
    let end = rest
        .find(' ')
        .unwrap_or_else(|| panic!("expected a space after the message id in: {text}"));
    rest[..end]
        .parse()
        .unwrap_or_else(|e| panic!("marker id {:?} was not a number: {e}", &rest[..end]))
}

#[test]
fn read_message_retrieves_the_elided_middle_and_survives_compaction() -> Result<()> {
    let _ring = broker_and_coordinator();

    // Unique per run -- same reasoning as context.rs's own test: the e2e
    // Postgres persists across runs, and `conversation_ref` is the stable
    // dedup key a fixed literal would silently accumulate history under.
    let run_id = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock before UNIX_EPOCH")
            .as_millis()
    );
    let conversation_ref = format!("conv-findings-{run_id}");

    let credential = seed_e2e_fixture(
        "http-e2e-findings",
        "findings-user",
        &["kubeclaw/read_message"],
        &[],
    )?;
    let credential_file = write_credential_file("findings", &credential);

    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let coordinator_addr = format!("http://127.0.0.1:{}", coord_pf.local_port);
    // KUBECLAW_MAX_MESSAGE_BYTES: the reference adapter's own default
    // (65_536) sits below the coordinator's ~100_000-char render-cap
    // threshold, so no message could ever reach that threshold through an
    // unmodified adapter. Raised here, for this test's own adapter process
    // only, to let the 160_023-byte message below actually reach the
    // coordinator instead of being rejected at the adapter with 413.
    let adapter = ChannelHttpProcess::start_with_env(
        &binary,
        &coordinator_addr,
        "http-e2e-findings",
        &credential_file,
        &[("KUBECLAW_MAX_MESSAGE_BYTES", "200000")],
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
            panic!("no SSE events at all: {body}")
        });
        assert_eq!(
            done["done"], true,
            "final rendered event wasn't done:true: {events:#?}"
        );
        Ok(done["text"].as_str().unwrap_or_default().to_string())
    };

    // A default-window deployment caps a user message over
    // KUBECLAW_CONTEXT_WINDOW_TOKENS/8*4 = 100_000 chars. 80_000 H's, a
    // unique sentinel, then 80_000 T's -- render's 3/4-head + 1/4-tail
    // split (75_000 head, 25_000 tail chars) keeps the sentinel (at
    // absolute offset 80_000) OUT of both kept ends, squarely inside the
    // elided middle.
    const SENTINEL: &str = "FINDINGS-SENTINEL-7f3a";
    let huge = format!("{}{}{}", "H".repeat(80_000), SENTINEL, "T".repeat(80_000));
    send(&huge, "f-1")?;

    // RECALL re-renders message[0] fresh: proves the sentinel is genuinely
    // ABSENT from what the model was shown (the control this test's own
    // retrieval assertion below needs to mean anything), and hands back
    // the marker this test parses the retained id from.
    let recalled = send("RECALL", "f-2")?;
    assert!(
        !recalled.contains(SENTINEL),
        "the capped prompt must not contain the sentinel: {recalled}"
    );
    assert!(
        recalled.contains("full content retained as message"),
        "expected a render marker: {recalled}"
    );
    let message_id = extract_retained_id(&recalled);

    // The offset of SENTINEL within the ORIGINAL (uncapped) text is
    // exactly 80_000 (the length of the leading H block) -- an offset
    // strictly inside render's elided middle (chars 75_000..135_023).
    let call_tool = format!(
        "CALL_TOOL:kubeclaw/read_message:{{\"message_id\": {message_id}, \"offset\": 80000}}"
    );
    let reply = send(&call_tool, "f-3")?;
    assert!(
        reply.contains(SENTINEL),
        "read_message must retrieve the elided middle: {reply}"
    );

    // Force a compaction (same PAD_TOKENS mechanism as context.rs), then
    // confirm the SAME id still retrieves the sentinel once the marker's
    // own row has itself been folded into the summary.
    send("PAD_TOKENS:200000 padded", "f-4")?;
    send("second", "f-5")?;

    let reply_after_compaction = send(&call_tool, "f-6")?;
    assert!(
        reply_after_compaction.contains(SENTINEL),
        "read_message must still retrieve the row after compaction: {reply_after_compaction}"
    );

    let summary_count = psql_scalar(&format!(
        "SELECT count(*) FROM conversation_summary s \
         JOIN conversation c ON c.id = s.conversation_id \
         WHERE c.conversation_ref = '{conversation_ref}'"
    ))?;
    assert!(
        summary_count.parse::<i64>().unwrap_or(0) >= 1,
        "expected at least one conversation_summary row for {conversation_ref}"
    );

    Ok(())
}

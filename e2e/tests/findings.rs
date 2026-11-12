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
        adopt_or_bring_up().map(|(ring, _)| ring)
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

/// Parses the id list out of `frame_summary`'s (crates/coordinator/src/turn/
/// context.rs) own `"Full content retained (not shown) for messages: 10, 20,
/// 30"` line -- optionally followed by `" (and N older)"`, which this strips
/// before splitting on `", "`. Mirrors `frame_summary`'s own formatting
/// rather than the pre-compaction render marker `extract_retained_id` reads
/// (a different line, from a different function, with a different shape).
///
/// Uses `rfind`, not `find`: fake-llm's scripted summarizer (its
/// `SUMMARIZE_SYSTEM_PREFIX` rule) echoes its *entire* input verbatim back
/// as the new summary's `content` -- so once a SECOND compaction has run
/// (observed happening here: `PAD_TOKENS`'s own directive stays live in the
/// still-uncompacted tail across turns, the same dynamic context.rs's own
/// compaction test tolerates, so a RECALL sent after the first compaction
/// can itself trigger another), that new content contains the PREVIOUS
/// summary's own framed text verbatim, marker line and all, nested inside
/// it with no newline separating it from what follows. `frame_summary`
/// always appends the CURRENT retained-ids line last, with nothing after
/// it, so the last occurrence -- never the first, which may be stale,
/// nested, nonsense -- is the one that reflects the ids this exact prompt's
/// summary actually carries.
fn extract_retained_ids_list(text: &str) -> Vec<i64> {
    let marker = "Full content retained (not shown) for messages: ";
    let start = text
        .rfind(marker)
        .unwrap_or_else(|| panic!("expected a retained-ids line in: {text}"))
        + marker.len();
    let rest = &text[start..];
    let line_end = rest.find('\n').unwrap_or(rest.len());
    let mut line = &rest[..line_end];
    if let Some(paren) = line.find(" (and ") {
        line = &line[..paren];
    }
    line.split(", ")
        .map(|s| {
            s.trim()
                .parse()
                .unwrap_or_else(|e| panic!("retained id {s:?} was not a number: {e}"))
        })
        .collect()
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
        let done = events
            .last()
            .unwrap_or_else(|| panic!("no SSE events at all: {body}"));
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
    //
    // These constants assume the cluster's default
    // KUBECLAW_CONTEXT_WINDOW_TOKENS (200,000). If that default is
    // overridden, the render-cap threshold above shifts and the RECALL
    // control assertion below (sentinel absent from the capped prompt)
    // fails loudly -- the constants here must be recomputed to match.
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
    // confirm the id still retrieves the sentinel once the marker's own row
    // has itself been folded into the summary.
    send("PAD_TOKENS:200000 padded", "f-4")?;
    send("second", "f-5")?;

    // F14 (docs/specs/2026-09-24-v2-m2d-findings.md): after compaction,
    // `splice_prompt` (crates/coordinator/src/turn/mod.rs) pushes
    // `frame_summary` as messages[0] on every later turn, so RECALL's rule
    // (fake-llm: last-user-text "RECALL" echoes `messages.first()`) now
    // returns the framed summary, not the raw first message the way the
    // pre-compaction RECALL above did (context.rs's own compaction test
    // establishes the same before/after RECALL contrast). `frame_summary`'s
    // own retained-ids line is what this test parses the post-compaction id
    // from -- observed from the real prompt the model was shown, not
    // assumed to still equal the pre-compaction `message_id`.
    let recalled_after_compaction = send("RECALL", "f-6")?;
    assert!(
        recalled_after_compaction.contains("Full content retained (not shown) for messages:"),
        "expected the post-compaction summary to carry a retained-ids line: {recalled_after_compaction}"
    );
    let retained_ids = extract_retained_ids_list(&recalled_after_compaction);
    assert!(
        retained_ids.contains(&message_id),
        "expected the retained-ids line to include the elided message's id {message_id}: {retained_ids:?}"
    );
    let post_compaction_id = *retained_ids
        .iter()
        .find(|&&id| id == message_id)
        .expect("just asserted retained_ids.contains(&message_id)");

    // Built from the id parsed off the retained-ids line above, not by
    // reusing the pre-compaction `call_tool` string -- this is the whole
    // point of F14's retrieval-survives-compaction guarantee: the id a
    // caller would actually have in hand at this point in a real
    // conversation is the one named in the summary it was just shown, not
    // one carried over from before the fold.
    let post_compaction_call_tool = format!(
        "CALL_TOOL:kubeclaw/read_message:{{\"message_id\": {post_compaction_id}, \"offset\": 80000}}"
    );
    let reply_after_compaction = send(&post_compaction_call_tool, "f-7")?;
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

    // F14's actual persisted contract: the newest summary row's own
    // `retained_message_ids` column (crates/store/migrations/
    // 0017_summary_retained_ids.sql), not merely the rendered line above,
    // must carry the elided id. `conversation_summary_latest_idx` orders by
    // `covers_through_message_id DESC`, same ordering used here.
    let retains_message_id = psql_scalar(&format!(
        "SELECT ({message_id} = ANY(retained_message_ids))::text \
         FROM conversation_summary s \
         JOIN conversation c ON c.id = s.conversation_id \
         WHERE c.conversation_ref = '{conversation_ref}' \
         ORDER BY s.covers_through_message_id DESC \
         LIMIT 1"
    ))?;
    assert_eq!(
        retains_message_id, "true",
        "expected the newest conversation_summary row's retained_message_ids to contain {message_id}"
    );

    Ok(())
}

// e2e/tests/turn.rs
//
// The M2a vertical slice M1 structurally could not build (M1 had no
// coordinator): a real channel adapter -> the real coordinator -> the fake
// LLM through the real broker -> a real tool Job -> a reply rendered back
// to the adapter. Plus an originated turn firing on a schedule.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh`, and must run with
// `--test-threads=1` (see e2e/tests/egress.rs's own header reasoning,
// which applies identically here: this suite's setup assumes serial
// execution against one shared cluster).
mod support;

use std::io::Write;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use base64::Engine;
use kubeclaw_broker::KeyRing;
use sha2::{Digest, Sha256};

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
        "kubeclaw-e2e-turn-credential-{name}-{}",
        std::process::id()
    ));
    let mut f = std::fs::File::create(&path).expect("failed to create credential temp file");
    f.write_all(credential.as_bytes())
        .expect("failed to write channel credential to temp file");
    path
}

// ---------- test 1: a full turn through a real tool Job ----------

#[test]
fn full_turn_calls_fake_llm_and_a_real_tool_job_then_renders_the_reply() -> Result<()> {
    let _ring = broker_and_coordinator();

    let credential = seed_e2e_fixture(
        "http-e2e-main",
        "main-user",
        &["http_get"],
        &[("http_get", "tool-http-get:e2e", "echo-passthrough")],
    )?;
    let credential_file = write_credential_file("main", &credential);

    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let coordinator_addr = format!("http://127.0.0.1:{}", coord_pf.local_port);
    let adapter = ChannelHttpProcess::start(
        &binary,
        &coordinator_addr,
        "http-e2e-main",
        &credential_file,
    )?;

    // The coordinator answers a good Register with `Registered`; the reference adapter logs the instance id.
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while !adapter
        .log()
        .contains("registered with the coordinator")
    {
        assert!(
            std::time::Instant::now() < deadline,
            "the reference adapter never logged the Registered frame: {}",
            adapter.log()
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(
        adapter.log().contains("http-e2e-main"),
        "the Registered log line must name the instance: {}",
        adapter.log()
    );

    let client = reqwest::blocking::Client::new();
    let resp = client
        .post(format!("http://{}/message", adapter.http_addr))
        .json(&serde_json::json!({
            "user": "e2e-user",
            "conversation": "conv-main",
            "text": "CALL_TOOL:http_get:{\"path\":\"/get\"}",
            "idempotency_key": "turn-main-1"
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
    let text = done["text"].as_str().unwrap_or_default();

    // Distinguishes "the coordinator produced a reply" from "the test's own
    // HTTP client returned early": a bare status-200 with an empty or
    // trivially-default body would pass a status-code-only check, so this
    // asserts on the actual rendered content and on which path produced it.
    assert!(
        !text.starts_with("echo:"),
        "reply took the plain echo path instead of the tool-call path - the model's \
         tool_use was apparently never acted on: {text:?}"
    );
    assert!(
        text.contains("tool result received:"),
        "reply doesn't look like it went through the full tool-call round trip: {text:?}"
    );
    assert!(
        text.to_lowercase().contains("url"),
        "the summarised tool result doesn't look like it came from a real upstream call \
         (go-httpbin's /get response always echoes a 'url' field): {text:?}"
    );

    // Positive control that the LLM call really went through the broker,
    // not directly to fake-llm: the broker stamps the real
    // anthropic-fake-key secret onto the request before fake-llm ever sees
    // it (same "observe what really happened" style as
    // e2e/tests/egress.rs's credentialed-route assertion).
    let llm_pf = PortForward::start("fake-llm", 8080)?;
    let headers: serde_json::Value = client
        .get(format!(
            "http://127.0.0.1:{}/debug/headers",
            llm_pf.local_port
        ))
        .send()
        .context("GET /debug/headers on fake-llm failed")?
        .json()
        .context("parsing /debug/headers body")?;
    let saw_stamped_secret = headers["headers"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .any(|h| {
            h[1].as_str()
                .unwrap_or("")
                .contains("fake-anthropic-key-e2e")
        });
    assert!(
        saw_stamped_secret,
        "fake-llm never saw the broker-stamped anthropic credential - the coordinator's \
         LLM call may have bypassed the broker entirely: {headers:#?}"
    );
    Ok(())
}

// ---------- test 2: an originated turn fires with the pinned identity ----------

#[test]
fn originated_turn_fires_with_the_pinned_principal_not_an_injected_one() -> Result<()> {
    let _ring = broker_and_coordinator();

    // Deliberately create ONLY the pinned principal's fixture. "someone-else"
    // -- the identity the schedule-creation call below tries to inject as a
    // tool argument -- is never created and holds zero grants. Per the M2a
    // plan's Global Constraints, "principal, conversation_ref and
    // channel_instance are never tool arguments" - if the coordinator ever
    // honoured this injected value instead of the one pinned from turn
    // context, fire-time re-authorization (M2a spec §6.2) would run as
    // "someone-else", find no grants, and deny - so no Job would ever
    // appear below. A Job appearing at all is therefore direct, black-box
    // proof the pinned principal was used, not the injected one.
    let credential = seed_e2e_fixture(
        "http-e2e-origin",
        "schedule-user",
        &["kubeclaw/schedule_turn", "http_get"],
        &[("http_get", "tool-http-get:e2e", "echo-passthrough")],
    )?;
    let credential_file = write_credential_file("origin", &credential);

    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let coordinator_addr = format!("http://127.0.0.1:{}", coord_pf.local_port);
    let adapter = ChannelHttpProcess::start(
        &binary,
        &coordinator_addr,
        "http-e2e-origin",
        &credential_file,
    )?;

    let fire_at = chrono::Utc::now() + chrono::Duration::seconds(8);
    let schedule_args = serde_json::json!({
        "payload": "CALL_TOOL:http_get:{\"path\":\"/get\"}",
        "at": fire_at.to_rfc3339(),
        // FORBIDDEN arguments (Global Constraints) - injecting them here is
        // the actual test of the pinning rule, not incidental noise.
        "principal": "someone-else",
        "conversation_ref": "forged-conversation",
    });
    let directive = format!("CALL_TOOL:kubeclaw/schedule_turn:{schedule_args}");

    let jobs_before = job_names()?;

    let client = reqwest::blocking::Client::new();
    let resp = client
        .post(format!("http://{}/message", adapter.http_addr))
        .json(&serde_json::json!({
            "user": "e2e-user",
            "conversation": "conv-origin",
            "text": directive,
            "idempotency_key": "turn-origin-1"
        }))
        .timeout(Duration::from_secs(60))
        .send()
        .context("POST /message (schedule creation) failed")?;
    assert!(
        resp.status().is_success(),
        "channel-http returned {}",
        resp.status()
    );
    let body = resp.text().context("reading SSE body")?;
    let events = parse_sse_events(&body);
    let done = events
        .last()
        .unwrap_or_else(|| panic!("schedule-creation turn produced no SSE events at all: {body}"));
    assert_eq!(
        done["done"], true,
        "schedule-creation turn didn't complete: {events:#?}"
    );
    assert!(
        done["text"]
            .as_str()
            .unwrap_or_default()
            .contains("tool result received:"),
        "the schedule_turn built-in call doesn't look like it completed successfully: {done:#?}"
    );

    // Wait past `fire_at`, then poll for a new Job - the fired schedule's
    // own tool call, per its payload above.
    let deadline = Instant::now() + Duration::from_secs(45);
    let mut new_job: Option<String> = None;
    while Instant::now() < deadline {
        let now_jobs = job_names()?;
        if let Some(name) = now_jobs.iter().find(|j| !jobs_before.contains(j)) {
            new_job = Some(name.clone());
            break;
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    let new_job = new_job.unwrap_or_else(|| {
        panic!(
            "no new Job appeared within 45s of the schedule's fire time. Either the schedule \
             never fired at all, or (per this test's design) it fired as the injected \
             'someone-else' principal and was correctly denied for holding no grants - either \
             way, this is precisely the failure this test exists to catch."
        )
    });

    // Deliberately NOT `job_succeeded(&new_job)`. The coordinator's own
    // `JobCleanupGuard` deletes the Job (and its token Secret) as soon as
    // the turn finishes, so polling `kubectl get job` races the product's
    // reaper and loses it on a healthy cluster -- `NotFound` there means
    // "the turn completed and tidied up", the very outcome being asserted.
    // A test that fails because the product worked promptly is worse than
    // no test.
    //
    // The conversation row is permanent, so assert on that instead, using
    // the same signal `full_turn_calls_fake_llm_and_a_real_tool_job_then_
    // renders_the_reply` trusts: go-httpbin's /get always echoes a `url`
    // field, so its presence in the fired turn's final assistant message
    // proves the tool Job really ran and its output really came back
    // through the turn loop. That is strictly stronger than the old
    // assertion, which only established that a Job object once existed.
    //
    // `new_job` is still load-bearing above: a Job appearing at all is what
    // proves the fired turn ran as the pinned principal rather than the
    // injected "someone-else", who holds no grants and would have been
    // denied before any Job was created.
    let latest_assistant_text = "SELECT coalesce(m.content->0->>'text', '') \
         FROM message m JOIN conversation c ON c.id = m.conversation_id \
         WHERE c.conversation_ref = 'conv-origin' AND m.role = 'assistant' \
         ORDER BY m.created_at DESC LIMIT 1";

    let deadline2 = Instant::now() + Duration::from_secs(90);
    let last_seen = loop {
        let seen = psql_scalar(latest_assistant_text)?;
        // "tool result received: null" is the *creation* turn's own reply
        // (the `kubeclaw/schedule_turn` built-in returns `{"schedule_id": ...}`), which
        // is already in this conversation before the schedule ever fires --
        // so matching on "tool result received:" alone would pass instantly
        // without the fired turn having done anything at all.
        if seen.to_lowercase().contains("url") {
            break seen;
        }
        if Instant::now() >= deadline2 {
            panic!(
                "the fired schedule's Job {new_job} was created, but its result never came \
                 back through the turn loop within 90s. Latest assistant message in \
                 conv-origin was {seen:?}; expected it to carry go-httpbin's `url` \
                 field from the tool's own output."
            );
        }
        std::thread::sleep(Duration::from_secs(2));
    };
    assert!(
        last_seen.contains("tool result received:"),
        "the fired turn's final message carries tool output but didn't go through the \
         tool-result rendering path: {last_seen:?}"
    );
    Ok(())
}

// ---------- test 3: a timed-out tool Job is fully reaped ----------
//
// Carried forward from Task 4's review: `JobCleanupGuard` (crates/
// coordinator/src/jobs/k8s.rs) reaps the Job and its capability-token
// Secret via a detached `tokio::spawn` on `Drop`, which architecture §7.2
// requires ("Job reaped") on a timeout. Before this test, that guarantee
// was compile-verified only (`k8s.rs`'s own spec_tests build a `Job` spec
// and inspect its JSON -- none of them touch a live cluster or ever let a
// tool actually time out). This registers a tool pointing at an image that
// cannot exist locally under `imagePullPolicy: Never`, so its Job's Pod
// sits in Pending forever, `K8sJobRunner::wait_for_pod` blocks
// indefinitely, and only the outer `tokio::time::timeout` (this tool's
// declared `timeout_seconds` plus `TIMEOUT_SLACK`) ever resolves it --
// exactly `run_and_collect`'s own doc comment's "a pod that never leaves
// Pending ... times out exactly the same way a started-but-hung tool
// process does".
#[test]
fn a_timed_out_tool_jobs_job_and_token_secret_are_both_reaped() -> Result<()> {
    let _ring = broker_and_coordinator();

    let credential = seed_e2e_fixture(
        "http-e2e-stuck",
        "stuck-user",
        &["http_get_stuck"],
        &[(
            "http_get_stuck",
            // Never built by cluster-up.sh and not resolvable in any
            // registry, so the Pod is permanently stuck, not just slow.
            // (`build_job_spec` sets no `imagePullPolicy`, so kubelet does
            // genuinely attempt a pull and lands in ErrImagePull ->
            // ImagePullBackOff rather than ErrImageNeverPull. Either way it
            // never starts, which is all this test needs -- but the
            // distinction matters if you are ever reading this Pod's status
            // while debugging.)
            "kubeclaw-e2e-nonexistent-image:e2e",
            "echo-passthrough",
        )],
    )?;
    let credential_file = write_credential_file("stuck", &credential);

    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let coordinator_addr = format!("http://127.0.0.1:{}", coord_pf.local_port);
    let adapter = ChannelHttpProcess::start(
        &binary,
        &coordinator_addr,
        "http-e2e-stuck",
        &credential_file,
    )?;

    let jobs_before = job_names()?;
    let secrets_before = secret_names()?;

    let client = reqwest::blocking::Client::new();
    let resp = client
        .post(format!("http://{}/message", adapter.http_addr))
        .json(&serde_json::json!({
            "user": "e2e-user",
            "conversation": "conv-stuck",
            "text": "CALL_TOOL:http_get_stuck:{\"path\":\"/get\"}",
            "idempotency_key": "turn-stuck-1"
        }))
        // tool.timeout_seconds (30) + K8sJobRunner's TIMEOUT_SLACK (15s),
        // plus headroom for the turn's own quota/authorize/LLM round trips
        // and this HTTP hop.
        .timeout(Duration::from_secs(90))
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
        .unwrap_or_else(|| panic!("stuck-tool turn produced no SSE events at all: {body}"));
    assert_eq!(
        done["done"], true,
        "stuck-tool turn didn't complete: {events:#?}"
    );
    // Positive control that this really is the timeout path, not some
    // other failure shape: `job_result_to_content` (crates/coordinator/
    // src/turn/mod.rs) renders `JobResult::Timeout` as exactly this text.
    let text = done["text"].as_str().unwrap_or_default();
    assert!(
        text.contains("tool timed out"),
        "expected the turn to report the tool as timed out, got: {text:?}"
    );

    // The turn only completes once `K8sJobRunner::run` has already returned
    // `JobResult::Timeout` (job_result_to_content -> "tool timed out" is
    // synchronous with that return), so `JobCleanupGuard`'s detached
    // cleanup task has already been spawned by this point -- poll briefly
    // for it to finish, since the delete itself is still an async K8s API
    // call this test does not control the timing of.
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let new_jobs: Vec<String> = job_names()?
            .into_iter()
            .filter(|j| !jobs_before.contains(j))
            .collect();
        let new_secrets: Vec<String> = secret_names()?
            .into_iter()
            .filter(|s| !secrets_before.contains(s))
            .collect();
        if new_jobs.is_empty() && new_secrets.is_empty() {
            break;
        }
        if Instant::now() >= deadline {
            panic!(
                "the timed-out tool's Job and/or token Secret were never reaped: \
                 leftover jobs={new_jobs:?}, leftover secrets={new_secrets:?}"
            );
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    Ok(())
}

// ---------- test 4: a transient LLM 429 is retried through the real broker ----------
//
// fake-llm's `RETRY_ONCE_429` directive (reference/fake-llm/src/lib.rs's
// module docs) answers the first request whose last message carries this
// exact text with a bare HTTP 429, then answers the identical retry
// normally. This proves `AnthropicProvider::complete`'s bounded retry
// (architecture spec §7.2: "LLM 429 / overload -> bounded retry with
// backoff, then a turn error to the channel") actually recovers a
// transient overload end to end -- through the real broker and the real
// turn loop, not just against a wiremock fake in `anthropic.rs`'s own unit
// tests (which cover the same retry logic in isolation) or
// `turn_loop.rs`'s integration test (which covers it through the turn loop
// but still against a mock HTTP server standing in for the broker).
#[test]
fn a_transient_429_from_the_llm_is_retried_and_the_turn_still_completes() -> Result<()> {
    let _ring = broker_and_coordinator();

    let credential = seed_e2e_fixture("http-e2e-retry", "retry-user", &[], &[])?;
    let credential_file = write_credential_file("retry", &credential);

    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let coordinator_addr = format!("http://127.0.0.1:{}", coord_pf.local_port);
    let adapter = ChannelHttpProcess::start(
        &binary,
        &coordinator_addr,
        "http-e2e-retry",
        &credential_file,
    )?;

    // Unique per run: fake-llm fires RETRY_ONCE_429 once per exact text per
    // process, and its pod outlives e2e runs -- a fixed string would stop
    // producing the 429 on a re-run and this test would pass vacuously.
    let text = format!(
        "RETRY_ONCE_429 hello from the retry e2e test {}",
        std::process::id()
    );
    let client = reqwest::blocking::Client::new();
    let resp = client
        .post(format!("http://{}/message", adapter.http_addr))
        .json(&serde_json::json!({
            "user": "e2e-user",
            "conversation": format!("conv-retry-{}", std::process::id()),
            "text": text,
            "idempotency_key": format!("turn-retry-{}", std::process::id())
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
        panic!("no SSE events at all - the coordinator link or the turn itself never produced anything: {body}")
    });
    assert_eq!(
        done["done"], true,
        "final rendered event wasn't done:true: {events:#?}"
    );
    assert!(
        done["error"].is_null(),
        "the turn must complete normally once the retried request succeeds, not surface a \
         turn error: {events:#?}"
    );
    assert_eq!(
        done["text"].as_str().unwrap_or_default(),
        format!("echo: {text}"),
        "the reply must be fake-llm's normal scripted echo, proving the retried request -- \
         not just the first, 429'd one -- is what the turn actually completed with: {events:#?}"
    );
    Ok(())
}

// ---------- test 4b: History returns the transcript of a turn (issue #9) ----------
//
// After one turn through channel-http, the adapter's own `GET /history` vehicle route (which calls the coordinator's
// `History` rpc with the adapter's credential and instance id) returns the user message and the assistant reply, oldest
// first, with the sender's native identity on the user row; another conversation of the instance is NOT_FOUND (404).
#[test]
fn history_returns_the_user_and_assistant_messages_of_a_turn() -> Result<()> {
    let _ring = broker_and_coordinator();

    let credential = seed_e2e_fixture("http-e2e-history", "history-user", &[], &[])?;
    let credential_file = write_credential_file("history", &credential);

    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let coordinator_addr = format!("http://127.0.0.1:{}", coord_pf.local_port);
    let adapter = ChannelHttpProcess::start(
        &binary,
        &coordinator_addr,
        "http-e2e-history",
        &credential_file,
    )?;

    let conversation = format!("conv-history-{}", std::process::id());
    let text = format!("hello history {}", std::process::id());
    let client = reqwest::blocking::Client::new();
    let resp = client
        .post(format!("http://{}/message", adapter.http_addr))
        .json(&serde_json::json!({
            "user": "e2e-user",
            "conversation": conversation,
            "text": text,
            "idempotency_key": format!("turn-history-{}", std::process::id())
        }))
        .timeout(Duration::from_secs(60))
        .send()
        .context("POST /message failed")?;
    assert!(
        resp.status().is_success(),
        "channel-http returned {}",
        resp.status()
    );
    let _ = resp.text().context("reading SSE body")?;

    let resp = client
        .get(format!("http://{}/history", adapter.http_addr))
        .query(&[("conversation", conversation.as_str())])
        .timeout(Duration::from_secs(30))
        .send()
        .context("GET /history failed")?;
    assert!(
        resp.status().is_success(),
        "GET /history returned {}",
        resp.status()
    );
    let body: serde_json::Value = resp.json().context("GET /history was not JSON")?;
    let msgs = body["messages"].as_array().cloned().unwrap_or_default();
    assert_eq!(
        msgs.len(),
        2,
        "one user and one assistant message: {body:#}"
    );
    assert_eq!(msgs[0]["role"], "user");
    assert_eq!(msgs[0]["text"], text.as_str());
    assert_eq!(msgs[0]["native_identity"], "e2e-user");
    assert_eq!(msgs[1]["role"], "assistant");
    assert_eq!(msgs[1]["text"], format!("echo: {text}").as_str());
    assert_eq!(msgs[1]["native_identity"], "");
    assert!(msgs[0]["ts"].as_i64().unwrap_or(0) > 1_600_000_000_000);
    assert_eq!(body["next_before"], "");

    let missing = client
        .get(format!("http://{}/history", adapter.http_addr))
        .query(&[("conversation", "conv-that-never-existed")])
        .timeout(Duration::from_secs(30))
        .send()
        .context("GET /history (unknown) failed")?;
    assert_eq!(missing.status(), reqwest::StatusCode::NOT_FOUND);
    Ok(())
}

// ---------- test 4c: DeleteConversation erases a conversation end to end (issue #50) ----------
//
// One turn with an image attachment through channel-http, then the adapter's `POST /delete` vehicle route (which calls the
// coordinator's `DeleteConversation` rpc with the adapter's credential and instance id): `/history` is NOT_FOUND, the
// blob (fetched from the blob listener with the instance id and credential) is gone, a second delete is 404, and a new
// message on the SAME conversation ref starts a fresh history that holds only the new exchange.

/// A 1x1 PNG, the attachment this test uploads and then expects erased.
const ONE_PIXEL_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53,
    0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00,
    0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D, 0xB0, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E,
    0x44, 0xAE, 0x42, 0x60, 0x82,
];

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

#[test]
fn delete_conversation_erases_the_transcript_and_the_attachment_and_a_new_message_starts_fresh(
) -> Result<()> {
    support::ensure_control_plane()?;
    let _ring = broker_and_coordinator();

    let credential = seed_e2e_fixture("http-e2e-delete", "delete-user", &[], &[])?;
    let credential_file = write_credential_file("delete", &credential);
    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let coordinator_addr = format!("http://127.0.0.1:{}", coord_pf.local_port);
    let adapter = ChannelHttpProcess::start(
        &binary,
        &coordinator_addr,
        "http-e2e-delete",
        &credential_file,
    )?;
    let blob_pf = PortForward::start("coordinator", 9001)?;

    let client = reqwest::blocking::Client::new();
    let conversation = format!("conv-delete-{}", std::process::id());
    // Blobs dedupe per (instance, sha256) and the instance id is fixed, so the bytes are unique per run (a trailer after IEND;
    // the coordinator trusts the declared mime and does not decode): a conversation left by an earlier failed run can never
    // keep this run's blob alive.
    let mut png = ONE_PIXEL_PNG.to_vec();
    png.extend_from_slice(
        format!(
            "kubeclaw-delete-e2e-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        )
        .as_bytes(),
    );
    let post = |text: &str, key: &str, with_png: bool| -> Result<()> {
        let mut body = serde_json::json!({
            "user": "e2e-user", "conversation": conversation, "text": text, "idempotency_key": key,
        });
        if with_png {
            body["attachments"] = serde_json::json!([{
                "mime": "image/png",
                "data_base64": base64::engine::general_purpose::STANDARD.encode(&png),
            }]);
        }
        let resp = client
            .post(format!("http://{}/message", adapter.http_addr))
            .json(&body)
            .timeout(Duration::from_secs(60))
            .send()
            .context("POST /message failed")?;
        assert!(
            resp.status().is_success(),
            "channel-http returned {}",
            resp.status()
        );
        let _ = resp.text().context("reading SSE body")?;
        Ok(())
    };
    let history = |expect: reqwest::StatusCode| -> Result<serde_json::Value> {
        let resp = client
            .get(format!("http://{}/history", adapter.http_addr))
            .query(&[("conversation", conversation.as_str())])
            .timeout(Duration::from_secs(30))
            .send()
            .context("GET /history failed")?;
        assert_eq!(resp.status(), expect, "GET /history");
        Ok(if expect.is_success() {
            resp.json()?
        } else {
            serde_json::Value::Null
        })
    };
    let blob_status = |sha: &str| -> Result<reqwest::StatusCode> {
        Ok(client
            .get(format!(
                "http://127.0.0.1:{}/v1/blobs/{sha}",
                blob_pf.local_port
            ))
            .header("x-kubeclaw-instance", "http-e2e-delete")
            .header("authorization", format!("Bearer {}", credential.trim()))
            .timeout(Duration::from_secs(30))
            .send()
            .context("GET /v1/blobs failed")?
            .status())
    };
    let delete = || -> Result<reqwest::StatusCode> {
        Ok(client
            .post(format!("http://{}/delete", adapter.http_addr))
            .json(&serde_json::json!({ "conversation": conversation }))
            .timeout(Duration::from_secs(60))
            .send()
            .context("POST /delete failed")?
            .status())
    };

    let pid = std::process::id();
    post("first words", &format!("delete-1-{pid}"), true)?;
    let before = history(reqwest::StatusCode::OK)?;
    let sha = before["messages"][0]["attachments"][0]["sha256"]
        .as_str()
        .context("the user message must carry the attachment sha256")?
        .to_string();
    assert_eq!(sha, sha256_hex(&png));
    assert_eq!(
        blob_status(&sha)?,
        reqwest::StatusCode::OK,
        "the blob is fetchable before the delete"
    );

    assert_eq!(delete()?, reqwest::StatusCode::NO_CONTENT);
    history(reqwest::StatusCode::NOT_FOUND)?;
    assert_eq!(
        blob_status(&sha)?,
        reqwest::StatusCode::NOT_FOUND,
        "the unreferenced bytes are erased with the conversation"
    );
    assert_eq!(
        delete()?,
        reqwest::StatusCode::NOT_FOUND,
        "a second delete is NOT_FOUND, not an error"
    );

    post("second words", &format!("delete-2-{pid}"), false)?;
    let after = history(reqwest::StatusCode::OK)?;
    let msgs = after["messages"].as_array().cloned().unwrap_or_default();
    assert_eq!(msgs.len(), 2, "only the new exchange: {after:#}");
    assert_eq!(msgs[0]["text"], "second words");
    assert_eq!(msgs[1]["role"], "assistant");
    assert_eq!(msgs[1]["text"], "echo: second words");
    assert!(msgs[0]["attachments"]
        .as_array()
        .map(|a| a.is_empty())
        .unwrap_or(true));
    Ok(())
}

// ---------- test 5: a Job OOMKilled by its own memory limit ----------
//
// Architecture spec §7.2's other Job-level failure mode, alongside test 3's
// timeout: "Job timeout / OOM | Tool error to the model with stderr tail;
// Job reaped." `tool-http-get`'s own code has no large allocation of its
// own (`do_get`, reference/tool-http-get/src/main.rs, is a single small
// HTTP round trip) -- but `resp.text().await` there buffers the ENTIRE
// upstream response body into memory, and that body's size is controlled
// by the upstream this test points it at, not by the tool. Pointed at
// `echo-upstream`'s go-httpbin (already deployed, `echo-passthrough`
// catalog entry) and its `/drip?numbytes={n}` endpoint (NOT `/bytes/{n}`,
// which go-httpbin hard-caps at 100 KiB; `/drip` is bounded only by the
// `-max-body-size` echo-upstream.yaml raises to 32 MiB) under a tiny
// container memory limit, this reliably OOMKills the Job with no new tool
// image and no product change -- `tool.resources` is spliced verbatim into
// the Job's container `resources` (`build_job_spec`, crates/coordinator/
// src/jobs/k8s.rs), an unvalidated JSONB passthrough, so a fixture tool
// registered with `{"limits":{"memory":"8Mi"}}` gets a real k8s memory
// limit today.
//
// Sizing (chosen to OOM deterministically without depending on this
// binary's own baseline RSS, which this test cannot measure without
// running against a live cluster -- see the dispatch that asked for this
// test): the OOM body is 20_000_000 bytes (~19.07 MiB) against an 8Mi
// (~8.39 MB) limit -- more than double the limit in raw bytes alone, before
// counting this tiny static binary's own baseline footprint or `Vec`
// reallocation overhead while buffering, so crossing the limit mid-read is
// certain unless the baseline footprint alone already exceeded 8Mi (it
// does not: distroless-static Rust binaries this small typically sit in
// the low single-digit MiB at idle). The positive control's limit (64Mi)
// is chosen the same way in the other direction: even a generous baseline
// estimate plus a `/get`-sized body (already proven small and successful
// by test 1 above) leaves enormous headroom under 64Mi.
#[test]
fn an_oom_killed_tool_jobs_result_names_the_memory_kill_and_its_job_is_reaped() -> Result<()> {
    let _ring = broker_and_coordinator();

    let pid = std::process::id();
    let oom_tool = format!("oom_http_get_{pid}");
    let ok_tool = format!("ok_http_get_{pid}");
    let channel_instance_id = format!("http-e2e-oom-{pid}");

    let credential = seed_e2e_fixture_with_tool_resources(
        &channel_instance_id,
        &format!("oom-user-{pid}"),
        &[oom_tool.as_str(), ok_tool.as_str()],
        &[
            (
                oom_tool.as_str(),
                "tool-http-get:e2e",
                "echo-passthrough",
                r#"{"limits":{"memory":"8Mi"}}"#,
            ),
            (
                ok_tool.as_str(),
                "tool-http-get:e2e",
                "echo-passthrough",
                r#"{"limits":{"memory":"64Mi"}}"#,
            ),
        ],
    )?;
    let credential_file = write_credential_file(&format!("oom-{pid}"), &credential);

    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let coordinator_addr = format!("http://127.0.0.1:{}", coord_pf.local_port);
    let adapter = ChannelHttpProcess::start(
        &binary,
        &coordinator_addr,
        &channel_instance_id,
        &credential_file,
    )?;

    let jobs_before = job_names()?;
    let secrets_before = secret_names()?;

    let client = reqwest::blocking::Client::new();

    // ---- the OOM case ----
    let oom_directive =
        format!("CALL_TOOL:{oom_tool}:{{\"path\":\"/drip?numbytes=20000000&duration=0\"}}");
    let resp = client
        .post(format!("http://{}/message", adapter.http_addr))
        .json(&serde_json::json!({
            "user": "e2e-user",
            "conversation": format!("conv-oom-{pid}"),
            "text": oom_directive,
            "idempotency_key": format!("turn-oom-{pid}")
        }))
        // Same budget as test 3's timed-out case: tool.timeout_seconds (30)
        // + TIMEOUT_SLACK (15s), plus headroom for the turn's own
        // quota/authorize/LLM round trips and this HTTP hop -- though an
        // OOM kill is expected to resolve far sooner than a real timeout
        // would, since the kernel kills the container the moment it
        // crosses its cgroup memory limit rather than waiting out a
        // deadline.
        .timeout(Duration::from_secs(90))
        .send()
        .context("POST /message (oom case) failed")?;
    assert!(
        resp.status().is_success(),
        "channel-http returned {}",
        resp.status()
    );
    let body = resp.text().context("reading SSE body (oom case)")?;
    let events = parse_sse_events(&body);
    let done = events
        .last()
        .unwrap_or_else(|| panic!("oom-tool turn produced no SSE events at all: {body}"));
    assert_eq!(
        done["done"], true,
        "oom-tool turn didn't complete: {events:#?}"
    );
    // Spec §7.2: the turn continues (a tool-level error, not a turn-level
    // one) and the model sees the memory kill named, not a bare exit code
    // -- exactly what `interpret_completion`'s unit tests and
    // `run_turn_surfaces_an_oom_killed_tool_as_a_tool_result_error_and_continues`
    // (crates/coordinator/tests/turn_loop.rs) already pin at the
    // unit/integration tiers; this is the same claim proven end to end
    // against a real Kubernetes Job.
    let text = done["text"].as_str().unwrap_or_default();
    assert!(
        text.contains("OOMKilled") && text.to_lowercase().contains("memory"),
        "expected the turn to report the tool as killed for memory, got: {text:?}"
    );

    // "Job reaped" (spec §7.2), the same claim and the same technique test
    // 3 already uses: the turn only completes once `K8sJobRunner::run` has
    // already returned, at which point `JobCleanupGuard`'s detached cleanup
    // task has already been spawned -- poll briefly for it to finish.
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let new_jobs: Vec<String> = job_names()?
            .into_iter()
            .filter(|j| !jobs_before.contains(j))
            .collect();
        let new_secrets: Vec<String> = secret_names()?
            .into_iter()
            .filter(|s| !secrets_before.contains(s))
            .collect();
        if new_jobs.is_empty() && new_secrets.is_empty() {
            break;
        }
        if Instant::now() >= deadline {
            panic!(
                "the OOM-killed tool's Job and/or token Secret were never reaped: \
                 leftover jobs={new_jobs:?}, leftover secrets={new_secrets:?}"
            );
        }
        std::thread::sleep(Duration::from_secs(1));
    }

    // ---- positive control: same tool image, a generous limit, a small
    // body -- must succeed. Proves the OOM case above is really about the
    // tiny memory limit crossed against a large body, not that this image
    // or this fixture path is simply broken. ----
    let ok_directive = format!("CALL_TOOL:{ok_tool}:{{\"path\":\"/get\"}}");
    let resp = client
        .post(format!("http://{}/message", adapter.http_addr))
        .json(&serde_json::json!({
            "user": "e2e-user",
            "conversation": format!("conv-ok-{pid}"),
            "text": ok_directive,
            "idempotency_key": format!("turn-ok-{pid}")
        }))
        .timeout(Duration::from_secs(60))
        .send()
        .context("POST /message (positive control) failed")?;
    assert!(
        resp.status().is_success(),
        "channel-http returned {}",
        resp.status()
    );
    let body = resp.text().context("reading SSE body (positive control)")?;
    let events = parse_sse_events(&body);
    let done = events
        .last()
        .unwrap_or_else(|| panic!("positive-control turn produced no SSE events at all: {body}"));
    assert_eq!(
        done["done"], true,
        "positive-control turn didn't complete: {events:#?}"
    );
    let text = done["text"].as_str().unwrap_or_default();
    assert!(
        !text.contains("OOMKilled"),
        "the positive control (generous memory limit, small body) must not \
         OOM -- got: {text:?}"
    );
    assert!(
        text.contains("tool result received:") && text.to_lowercase().contains("url"),
        "the positive control's reply doesn't look like a real successful tool \
         result: {text:?}"
    );

    Ok(())
}

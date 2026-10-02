// e2e/tests/signed_webhook.rs
//
// The `signed_webhook` verification scheme end to end (risk 97
// gap-closure, docs/specs/2026-10-01-v2-signed-webhook.md): a real
// `reference/channel-webhook` vehicle forwards a raw, HMAC-signed
// Slack-Events-API-shaped HTTP POST over the gRPC channel link to a real
// coordinator, which verifies it against a real broker's `/verify`
// route (a `Destination::Verify` catalog entry, `e2e-slack-verify`,
// broker-catalog-patch.yaml) before deriving identity/text/conversation
// from the verified body alone (V6/V7/V21).
//
// Deviation from the task-6 brief (documented in the task-6 report):
// the vehicle is run as a plain local host process dialing the
// coordinator through a port-forward -- exactly how
// `channel_http_binary`/`ChannelHttpProcess` already run
// `reference/channel-http` -- rather than deployed as an in-cluster
// Kubernetes Deployment. Every other adapter deployed in-cluster
// (channel-irc, channel-matrix) is there because it must reach a real
// external server (Ergo, Conduit) through the broker's own tunnel;
// `channel-webhook` only ever receives a push (an HTTP POST) and has no
// such requirement, so it follows channel-http's own convention instead.
// `e2e/manifests/channel-webhook.yaml` and an `e2e/cluster-up.sh` image
// build block are therefore NOT added.
//
// `reference/channel-webhook`'s own reply-relay is a deliberate no-op
// (Task 1's own `dispatch` doc comment): a real signed_webhook adapter
// would post a reply through a vendor-specific chat API, never through
// this HTTP response. This file therefore reads the reply back the same
// way `turn.rs`'s own inline query does -- the latest assistant `message`
// row in the target `conversation` -- rather than from the vehicle's own
// HTTP surface.
//
// Also NOT covered here (deviation, documented): a conversation_ref claim
// that disagrees with the signed body's own `/event/channel` value. The
// real vehicle derives `conversation_ref` solely from the verified body
// (Task 6, Step 1) and has no lever to claim otherwise through its own
// HTTP surface by design -- producing that mismatch needs a raw gRPC
// client lying about `Inbound.conversation_ref` independently of the body
// it signs, which is exactly the scenario
// `crates/coordinator/tests/signed_webhook.rs::a_mismatched_conversation_ref_claim_is_refused`
// already proves end to end against a real Postgres-backed coordinator.
// Duplicating that at this layer would need bypassing the only vehicle
// this file exists to exercise, for no additional coverage.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh`; shares the live
// cluster with every other suite (compile-checked only per this repo's
// convention -- `cargo test --no-run`; the controller runs this suite).
mod support;

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use kubeclaw_broker::KeyRing;

use support::*;

const CHANNEL_TYPE: &str = "slack";
const CHANNEL_INSTANCE: &str = "e2e-slack-1";
/// Matches the `Destination::Verify` catalog entry
/// `e2e-manifests/broker-catalog-patch.yaml` adds for Task 6.
const VERIFY_ENTRY: &str = "e2e-slack-verify";
/// Matches `channel_instance.verification_namespace` below -- a real
/// Slack `team_id`-shaped value, not a literal team name.
const TEAM_ID: &str = "T0E2E";
const SLACK_USER: &str = "U1";
const ADMIN_USERNAME: &str = "e2e-signed-webhook-admin";
const ADMIN_PASSWORD: &str = "signed-webhook-correct-horse-battery";
const LOCAL_USERNAME: &str = "e2e-signed-webhook-alice";
/// Sha256 of the empty string -- same well-formed-but-meaningless digest
/// convention `irc.rs`/`tunnel.rs`/`registry_authz_dod.rs` already use for
/// a channel manifest's `image`, which nothing in this suite ever pulls
/// or runs (the vehicle is built and run locally, never scheduled).
const FAKE_DIGEST: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// The exact substring `wait_for_log_line` should find (after ANSI
/// stripping) in `deployment/coordinator`'s own logs for a given
/// `SignedWebhookReject` `reason()` string (`crates/coordinator/src/auth/
/// signed_webhook.rs`), proving THAT specific mechanism fired -- not just
/// that some reply never arrived, which a `ConfigInvalid`, a crash, or an
/// unrelated routing bug would also satisfy (fix round 1, spec-review
/// finding 1). Combines the fixed message text
/// (`crates/coordinator/src/channel/mod.rs`, the `SignedWebhook` dispatch
/// arm's `tracing::error!` call) with the reason AND this suite's one
/// `CHANNEL_INSTANCE`, so a reason logged by an earlier case in this same
/// file (a different reason string, but the same instance id) can never
/// satisfy a later one, and a same-named reason logged by some other
/// suite's own, differently-named instance can't either.
fn signed_webhook_reason_needle(reason: &str) -> String {
    format!(
        "rejecting turn: signed_webhook verification failed reason=\"{reason}\" instance_id={CHANNEL_INSTANCE}"
    )
}

fn broker_and_coordinator() -> &'static KeyRing {
    static KEYRING: std::sync::OnceLock<KeyRing> = std::sync::OnceLock::new();
    KEYRING.get_or_init(|| {
        bring_up_broker_and_coordinator()
            .expect("failed to seed the shared signing key and bring up broker + coordinator")
    })
}

// ---------- coordinator admin-surface plumbing (mirrors irc.rs's/
// matrix.rs's own AdminSession -- each file under tests/ compiles as its
// own crate, so this is deliberately duplicated, not shared) ----------

struct AdminSession {
    _admin_pf: PortForward,
    _pg_pf: PortForward,
    admin_addr: String,
    admin_binary: PathBuf,
    token: String,
}

fn admin_session() -> Result<AdminSession> {
    let admin_pf = PortForward::start("coordinator", 9002)?;
    let admin_addr = format!("http://127.0.0.1:{}", admin_pf.local_port);
    let admin_binary = admin_cli_binary()?;

    let pg_pf = PortForward::start("postgres", 5432)?;
    let database_url = format!(
        "postgres://kubeclaw:kubeclaw-e2e-password@127.0.0.1:{}/kubeclaw",
        pg_pf.local_port
    );
    let _ = psql_scalar(&format!(
        r#"DELETE FROM "user" WHERE username = '{ADMIN_USERNAME}'"#
    ));
    seed_local_admin(&database_url, ADMIN_USERNAME, ADMIN_PASSWORD)
        .context("seeding the local admin via kubeclaw-store seed")?;

    let (ok, token, stderr) = run_admin_cli(
        &admin_binary,
        &admin_addr,
        &["login", "--username", ADMIN_USERNAME, "--password-stdin"],
        Some(&format!("{ADMIN_PASSWORD}\n")),
    )?;
    if !ok {
        bail!("kubeclaw-admin login failed: {stderr}");
    }

    Ok(AdminSession {
        _admin_pf: admin_pf,
        _pg_pf: pg_pf,
        admin_addr,
        admin_binary,
        token,
    })
}

fn write_json_file(name: &str, body: &serde_json::Value) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "kubeclaw-e2e-signed-webhook-{name}-{}.json",
        std::process::id()
    ));
    std::fs::write(&path, serde_json::to_vec(body).expect("serialise")).expect("write json file");
    path
}

/// `registry put channel` (real production write path): `verification:
/// signed_webhook` plus the full `verification_config` worked example from
/// spec §10, swapped only for this suite's own catalog entry id/team id.
fn register_slack_channel_type(admin: &AdminSession) -> Result<()> {
    let file = write_json_file(
        "channel-type",
        &serde_json::json!({
            "type": CHANNEL_TYPE,
            "image": format!("registry.example/kubeclaw-channel-webhook@sha256:{FAKE_DIGEST}"),
            "credential_mode": "local",
            "verification": "signed_webhook",
            "allowed_entries": [],
            "features": {"streaming": false, "attachments": false, "threads": true, "reactions": false, "max_message_bytes": 65536},
            "verification_config": {
                "signature_header": "x-slack-signature",
                "signature_prefix": "v0=",
                "timestamp_header": "x-slack-request-timestamp",
                "basestring_template": "v0:{timestamp}:{body}",
                "max_skew_secs": 300,
                "identity": { "subject_pointer": "/event/user", "namespace_pointer": "/team_id" },
                "text_pointer": "/event/text",
                "conversation_pointer": "/event/channel",
                "thread_pointer": "/event/thread_ts",
                "guards": {
                    "require_equals": [
                        { "pointer": "/type", "value": "event_callback" },
                        { "pointer": "/event/type", "value": "message" }
                    ],
                    "require_present": ["/event/user", "/event/text"],
                    "require_absent": ["/event/bot_id", "/event/subtype"]
                }
            }
        }),
    );
    let result = run_admin_cli(
        &admin.admin_binary,
        &admin.admin_addr,
        &[
            "registry",
            "put",
            "channel",
            "--file",
            file.to_str().unwrap(),
            "--token",
            &admin.token,
        ],
        None,
    );
    let _ = std::fs::remove_file(&file);
    let (ok, _out, stderr) = result?;
    if !ok {
        bail!("registering channel type {CHANNEL_TYPE:?} failed: {stderr}");
    }
    Ok(())
}

/// `channel-instance put --file ... --credential-out <tmp>` naming the
/// `e2e-slack-verify` broker entry as this instance's signing credential
/// (V4+V15) and `T0E2E` as its expected namespace (V20: one secret, one
/// instance). Defensively deletes any stale row first, same reasoning as
/// `irc.rs`'s own `put_channel_instance`.
fn put_channel_instance(admin: &AdminSession) -> Result<String> {
    let _ = run_admin_cli(
        &admin.admin_binary,
        &admin.admin_addr,
        &[
            "channel-instance",
            "delete",
            CHANNEL_INSTANCE,
            "--token",
            &admin.token,
        ],
        None,
    );
    let file = write_json_file(
        "instance",
        &serde_json::json!({
            "id": CHANNEL_INSTANCE,
            "type": CHANNEL_TYPE,
            "config": {},
            "verification_credential": VERIFY_ENTRY,
            "verification_namespace": TEAM_ID,
        }),
    );
    let out_path = std::env::temp_dir().join(format!(
        "kubeclaw-e2e-signed-webhook-credential-{}",
        std::process::id()
    ));
    let result = run_admin_cli(
        &admin.admin_binary,
        &admin.admin_addr,
        &[
            "channel-instance",
            "put",
            "--file",
            file.to_str().unwrap(),
            "--token",
            &admin.token,
            "--credential-out",
            out_path.to_str().unwrap(),
        ],
        None,
    );
    let _ = std::fs::remove_file(&file);
    let (ok, _out, stderr) = result?;
    if !ok {
        let _ = std::fs::remove_file(&out_path);
        bail!("PUT channel-instance {CHANNEL_INSTANCE:?} failed: {stderr}");
    }
    let credential = std::fs::read_to_string(&out_path)
        .context("reading the minted channel credential from --credential-out")?;
    let _ = std::fs::remove_file(&out_path);
    Ok(credential.trim().to_string())
}

fn create_local_user(admin: &AdminSession) -> Result<()> {
    let _ = psql_scalar(&format!(
        r#"DELETE FROM "user" WHERE username = '{LOCAL_USERNAME}'"#
    ));
    let (ok, _out, stderr) = run_admin_cli(
        &admin.admin_binary,
        &admin.admin_addr,
        &[
            "user",
            "create",
            "--username",
            LOCAL_USERNAME,
            "--token",
            &admin.token,
        ],
        None,
    )?;
    if !ok {
        bail!("creating local user {LOCAL_USERNAME:?} failed: {stderr}");
    }
    Ok(())
}

/// `link-identity` (V6): provider `channel:e2e-slack-1`, subject
/// `"{namespace}:{subject}"` -- `T0E2E:U1`, matching the verification
/// pipeline's own identity formula exactly (never the adapter's bare
/// claim, which this adapter doesn't even carry for this scheme).
fn link_identity(admin: &AdminSession) -> Result<()> {
    let subject = format!("{TEAM_ID}:{SLACK_USER}");
    let _ = run_admin_cli(
        &admin.admin_binary,
        &admin.admin_addr,
        &[
            "unlink-identity",
            "--provider",
            &format!("channel:{CHANNEL_INSTANCE}"),
            "--subject",
            &subject,
            "--token",
            &admin.token,
        ],
        None,
    );
    let (ok, _out, stderr) = run_admin_cli(
        &admin.admin_binary,
        &admin.admin_addr,
        &[
            "link-identity",
            "--provider",
            &format!("channel:{CHANNEL_INSTANCE}"),
            "--subject",
            &subject,
            "--username",
            LOCAL_USERNAME,
            "--token",
            &admin.token,
        ],
        None,
    )?;
    if !ok {
        bail!("linking {subject} failed: {stderr}");
    }
    Ok(())
}

/// Quota buckets (crates/coordinator/src/quota.rs): both required for the
/// turn to run at all (`check_and_consume` fails closed otherwise), same
/// reasoning as `matrix.rs`'s own identical seeding -- a plain-text "echo"
/// turn with no tool call leaves no other principal-keyed mark in this
/// schema, so this suite doesn't read these back, only seeds them.
fn seed_quota(linked_user_id: &str) -> Result<()> {
    psql_scalar(&format!(
        "INSERT INTO quota_bucket (channel_instance_id, kind, tokens, capacity, refill_per_second, updated_at) \
         VALUES ('{CHANNEL_INSTANCE}', 'llm_turn', 1000, 1000, 10, now()) \
         ON CONFLICT (channel_instance_id, kind) WHERE principal IS NULL \
         DO UPDATE SET tokens = 1000, capacity = 1000, refill_per_second = 10, updated_at = now()"
    ))?;
    psql_scalar(&format!(
        "INSERT INTO quota_bucket (principal, kind, tokens, capacity, refill_per_second, updated_at) \
         VALUES ('{linked_user_id}', 'llm_turn', 1000, 1000, 10, now()) \
         ON CONFLICT (principal, kind) WHERE channel_instance_id IS NULL \
         DO UPDATE SET tokens = 1000, capacity = 1000, refill_per_second = 10, updated_at = now()"
    ))?;
    Ok(())
}

/// RAII guard: tears down every row this suite creates (best-effort, same
/// `let _ =` convention as `irc.rs`'s own `TestFixtures`).
struct TestFixtures {
    admin_binary: PathBuf,
    admin_addr: String,
    token: String,
}

impl Drop for TestFixtures {
    fn drop(&mut self) {
        let subject = format!("{TEAM_ID}:{SLACK_USER}");
        let _ = run_admin_cli(
            &self.admin_binary,
            &self.admin_addr,
            &[
                "unlink-identity",
                "--provider",
                &format!("channel:{CHANNEL_INSTANCE}"),
                "--subject",
                &subject,
                "--token",
                &self.token,
            ],
            None,
        );
        let _ = run_admin_cli(
            &self.admin_binary,
            &self.admin_addr,
            &[
                "channel-instance",
                "delete",
                CHANNEL_INSTANCE,
                "--token",
                &self.token,
            ],
            None,
        );
        let _ = run_admin_cli(
            &self.admin_binary,
            &self.admin_addr,
            &[
                "registry",
                "delete",
                "channel",
                "--name",
                CHANNEL_TYPE,
                "--token",
                &self.token,
            ],
            None,
        );
        let _ = psql_scalar(&format!(
            "DELETE FROM quota_bucket WHERE channel_instance_id = '{CHANNEL_INSTANCE}'"
        ));
    }
}

/// POSTs `signed` at the real vehicle's own `/webhook` listener, returning
/// the HTTP status it answered with -- always 202 if the vehicle itself
/// accepted the body onto its outbox, regardless of whether the
/// coordinator later refuses it (rejection is entirely server-side, Task
/// 6 Step 1's own design).
fn post_webhook(adapter: &WebhookProcess, signed: &SignedSlackEvent) -> Result<u16> {
    let client = reqwest::blocking::Client::new();
    let mut req = client
        .post(format!("http://{}/webhook", adapter.http_addr))
        .timeout(Duration::from_secs(10))
        .body(signed.body.clone());
    for (k, v) in &signed.headers {
        req = req.header(k.as_str(), v.as_str());
    }
    let resp = req.send().context("POST /webhook failed")?;
    Ok(resp.status().as_u16())
}

#[test]
fn signed_webhook_scheme_e2e() -> Result<()> {
    broker_and_coordinator();
    let admin = admin_session()?;
    let _fixtures = TestFixtures {
        admin_binary: admin.admin_binary.clone(),
        admin_addr: admin.admin_addr.clone(),
        token: admin.token.clone(),
    };

    // ---------- setup, through the production admin paths (controller
    // ruling 1, same convention irc.rs/matrix.rs already establish) ----------
    register_slack_channel_type(&admin)?;
    let channel_credential = put_channel_instance(&admin)?;
    create_local_user(&admin)?;
    link_identity(&admin)?;
    let linked_user_id = psql_scalar(&format!(
        r#"SELECT id FROM "user" WHERE username = '{LOCAL_USERNAME}'"#
    ))?;
    if linked_user_id.is_empty() {
        bail!("HARNESS_BROKEN: {LOCAL_USERNAME} was not created");
    }
    seed_quota(&linked_user_id)?;

    // The broker's e2e-only signing secret -- fixed, never a real Slack
    // signing secret (E2E_SLACK_SIGNING_SECRET's own doc comment).
    patch_secret_string(
        "broker-credentials",
        "slack-signing-secret",
        E2E_SLACK_SIGNING_SECRET,
    )
    .context("seeding the e2e signing secret into broker-credentials")?;
    restart_deployment_and_wait_stable("broker", "app=broker")
        .context("restarting the broker after seeding slack-signing-secret")?;

    let credential_file = std::env::temp_dir().join(format!(
        "kubeclaw-e2e-signed-webhook-channel-credential-{}",
        std::process::id()
    ));
    std::fs::write(&credential_file, &channel_credential)
        .context("writing the channel credential to a temp file for the vehicle to read")?;

    let binary = channel_webhook_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let coordinator_addr = format!("http://127.0.0.1:{}", coord_pf.local_port);
    let adapter = WebhookProcess::start(
        &binary,
        &coordinator_addr,
        CHANNEL_INSTANCE,
        &credential_file,
    )?;

    // ---------- 1. positive: a correctly signed event round-trips to a
    // reply in the linked user's conversation ----------
    let positive = sign_slack_event(
        TEAM_ID,
        SLACK_USER,
        "C1",
        "hello bot",
        "event_callback",
        None,
        0,
    );
    let status = post_webhook(&adapter, &positive)?;
    assert_eq!(
        status, 202,
        "the vehicle itself must always 202 a well-formed POST"
    );
    let reply = await_reply_in_conversation("C1", Duration::from_secs(60))
        .context("a correctly signed event must round-trip to a reply")?;
    assert!(
        reply.to_lowercase().contains("hello"),
        "expected the fake LLM's echo of the signed text, got {reply:?}"
    );

    // ---------- 2. negative: a tampered body (bad signature) ----------
    let mut tampered = sign_slack_event(
        TEAM_ID,
        SLACK_USER,
        "C-TAMPER",
        "hello",
        "event_callback",
        None,
        0,
    );
    // Flips one bit inside the plaintext "hello" value, AFTER signing --
    // 'h' (0x68) -> 'i' (0x69), staying valid JSON and valid UTF-8, so
    // this exercises `signature_invalid` specifically (step 10 of the
    // pipeline), not an incidental `not_json` from corrupting the
    // surrounding syntax a less careful byte flip (e.g. the body's final
    // `}`) would produce instead.
    let needle = b"hello";
    let pos = tampered
        .body
        .windows(needle.len())
        .position(|w| w == needle)
        .expect("the signed body must contain its own plaintext text value");
    tampered.body[pos] ^= 0x01;
    post_webhook(&adapter, &tampered)?;
    wait_for_log_line(
        "coordinator",
        &signed_webhook_reason_needle("signature_invalid"),
        Duration::from_secs(30),
    )
    .context("the coordinator must log signature_invalid for the tampered body")?;
    assert_no_reply_in_conversation("C-TAMPER", Duration::from_secs(10))
        .context("a tampered (badly signed) body must never produce a reply")?;

    // ---------- 3. negative: a stale timestamp ----------
    let stale = sign_slack_event(
        TEAM_ID,
        SLACK_USER,
        "C-STALE",
        "hello",
        "event_callback",
        None,
        600,
    );
    post_webhook(&adapter, &stale)?;
    wait_for_log_line(
        "coordinator",
        &signed_webhook_reason_needle("skew"),
        Duration::from_secs(30),
    )
    .context("the coordinator must log skew for the stale timestamp")?;
    assert_no_reply_in_conversation("C-STALE", Duration::from_secs(10))
        .context("a stale (out-of-skew) timestamp must never produce a reply")?;

    // ---------- 4. negative: a foreign namespace, genuinely signed ----------
    // R-SW11 (spec-review minor finding, accepted): this reuses the
    // single `e2e-slack-verify` instance/secret and only varies the
    // signed body's `team_id`, narrower than spec §6's "a second
    // instance/secret pair" wording for this scenario. The stronger
    // two-instance/two-secret variant is already covered at integration
    // level by `crates/coordinator/tests/signed_webhook.rs::a_request_whose_namespace_does_not_match_the_instance_is_refused_even_with_a_valid_signature`.
    let foreign = sign_slack_event(
        "T-NOT-E2E",
        SLACK_USER,
        "C-FOREIGN",
        "hello",
        "event_callback",
        None,
        0,
    );
    post_webhook(&adapter, &foreign)?;
    wait_for_log_line(
        "coordinator",
        &signed_webhook_reason_needle("namespace_mismatch"),
        Duration::from_secs(30),
    )
    .context("the coordinator must log namespace_mismatch for the foreign team_id")?;
    assert_no_reply_in_conversation("C-FOREIGN", Duration::from_secs(10)).context(
        "a genuinely signed event for the wrong verification_namespace must never produce a reply",
    )?;

    // ---------- 5. negative: a bot-authored event (require_absent guard) ----------
    let bot = sign_slack_event(
        TEAM_ID,
        SLACK_USER,
        "C-BOT",
        "echo",
        "event_callback",
        Some("B1"),
        0,
    );
    post_webhook(&adapter, &bot)?;
    wait_for_log_line(
        "coordinator",
        &signed_webhook_reason_needle("guard"),
        Duration::from_secs(30),
    )
    .context("the coordinator must log guard for the bot-authored event")?;
    assert_no_reply_in_conversation("C-BOT", Duration::from_secs(10))
        .context("a bot-authored event must never produce a reply")?;

    // ---------- 6. negative: replay (the identical signed request twice) ----------
    // Fix round 1 (spec-review finding 1): unlike the other four
    // negatives, this one's rejection reason is NOT currently
    // distinguishable in the coordinator's logs, so this case is left
    // with only the no-second-reply check below -- documented here
    // rather than silently left looking equivalent to the other four.
    // The duplicate-delivery path (`crates/coordinator/src/channel/
    // mod.rs`, the `mark_inbound_seen` `Ok(false)` arm) logs via
    // `tracing::debug!("dropping duplicate inbound delivery", ...)`, not
    // `tracing::error!` -- and this coordinator's `main()`
    // (`crates/coordinator/src/bin/kubeclaw-coordinator.rs`) calls the
    // plain `tracing_subscriber::fmt::init()` with no `EnvFilter`/
    // `RUST_LOG`, which defaults to the `INFO` level. Confirmed
    // empirically (a throwaway probe against this repo's own pinned
    // `tracing`/`tracing-subscriber` versions): a `tracing::debug!` call
    // produces no output at all under that default, while an `error!`
    // call on the same line shape does. No `RUST_LOG` override is set
    // anywhere in `deploy/base/coordinator.yaml` or its overlays, so this
    // line is not currently visible in `kubectl logs` in this
    // deployment. Not fixed here per the controller's instruction not to
    // change coordinator code in this round.
    let once = sign_slack_event(
        TEAM_ID,
        SLACK_USER,
        "C-REPLAY",
        "hello once",
        "event_callback",
        None,
        0,
    );
    post_webhook(&adapter, &once)?;
    await_reply_in_conversation("C-REPLAY", Duration::from_secs(60))
        .context("the first delivery of a fresh signed request must produce a reply")?;
    let before = count_replies_in_conversation("C-REPLAY")?;
    post_webhook(&adapter, &once)?; // identical request, again
    std::thread::sleep(Duration::from_secs(5));
    let after = count_replies_in_conversation("C-REPLAY")?;
    assert_eq!(
        before, after,
        "a replayed signed request must never produce a second reply"
    );

    let _ = std::fs::remove_file(&credential_file);
    Ok(())
}

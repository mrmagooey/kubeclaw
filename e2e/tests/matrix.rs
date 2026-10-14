// e2e/tests/matrix.rs
//
// M2d Task 7: proves the Matrix channel (docs/specs/2026-09-23-v2-m2d-
// matrix.md §7-§9, M16) against a REAL Conduit homeserver (e2e/manifests/
// conduit.yaml) -- registered users talking in a room to the KubeClaw bot,
// with replies from the fake LLM, the coordinator verifying every sender
// against the homeserver itself (never trusting the adapter's own claim),
// deduplicating deliveries, and resolving linked users.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` with
// e2e/manifests/conduit.yaml, channel-matrix.yaml and the matrix-client/
// matrix-verify broker-catalog entries (broker.yaml) applied, the
// coordinator rolled out with KUBECLAW_BROKER_MATRIX_VERIFY_URL set
// (coordinator.yaml), and the `kubeclaw-coordinator:e2e`/
// `kubeclaw-channel-matrix:e2e` images present in minikube's docker
// daemon. Must run with `--test-threads=1` (same reasoning as every other
// file in this crate: they all share one live namespace).
mod support;

use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use kubeclaw_broker::KeyRing;

use support::*;

const CONDUIT_SERVER_NAME: &str = "conduit.kubeclaw-e2e.svc.cluster.local";
const MATRIX_CHANNEL_INSTANCE: &str = "matrix-e2e";
/// `crates/store/src/lib.rs::ANONYMOUS_PRINCIPAL` -- the fixed, seeded
/// principal a `matrix_event` turn resolves to when its (verified) sender
/// has no linked identity yet (M14). Duplicated as a literal, not
/// imported, because this crate depends on `kubeclaw-broker` but not
/// `kubeclaw-store` -- one UUID literal is cheaper than a new path
/// dependency for a single constant.
const ANONYMOUS_PRINCIPAL: &str = "00000000-0000-0000-0000-000000000001";

fn broker_and_coordinator() -> &'static KeyRing {
    static KEYRING: OnceLock<KeyRing> = OnceLock::new();
    KEYRING.get_or_init(|| {
        bring_up_broker_and_coordinator()
            .expect("failed to seed the shared signing key and bring up broker + coordinator")
    })
}

fn wait_for_ready(name: &str) -> Result<()> {
    let outcome = wait_for_deployment(name, Duration::from_secs(90));
    if outcome != RolloutOutcome::Ready {
        bail!("HARNESS_BROKEN: deployment/{name} never became Ready -- is its manifest applied and image built?");
    }
    Ok(())
}

// ---------- misc process helpers ----------

/// Shells out to the system `base64 -d` rather than adding a dependency
/// for one decode call -- the tool is already what the task brief's own
/// documented runbook uses to read the Conduit registration token.
fn base64_decode(encoded: &str) -> Result<String> {
    let mut child = Command::new("base64")
        .arg("-d")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to spawn `base64 -d` - is coreutils' base64 on PATH?")?;
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(encoded.as_bytes())
        .context("failed to write to `base64 -d` stdin")?;
    let out = child
        .wait_with_output()
        .context("failed to wait for `base64 -d`")?;
    if !out.status.success() {
        bail!(
            "`base64 -d` failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn conduit_registration_token() -> Result<String> {
    let encoded = kubectl(&[
        "-n",
        NAMESPACE,
        "get",
        "secret",
        "conduit-registration",
        "-o",
        "jsonpath={.data.token}",
    ])?;
    base64_decode(encoded.trim())
}

// `run_admin_cli` lives in support/mod.rs (M2d Task 7 fix round 1: was
// duplicated here and in identity.rs; moved to the shared module instead
// of copy-pasted a second time).

// ---------- Matrix client-server helpers, driven directly against Conduit ----------
//
// Alice is a real (external) user, so -- unlike the bot, which must go
// through the broker (T1 egress: broker + coordinator only) -- driving her
// side of the conversation straight against a `conduit` port-forward is
// the correct shape here, not a shortcut: it is exactly what a real Matrix
// client does.

/// Percent-encodes one URL path/query segment, RFC 3986 unreserved chars
/// passed through unchanged -- same shape and reasoning as
/// `crates/coordinator/src/auth/matrix.rs`'s own
/// `percent_encode_path_segment` (Matrix room/event ids and sync tokens
/// routinely carry `!`, `$`, `:`, none of which are safe unescaped).
/// Duplicated, not imported: that function lives in the coordinator crate,
/// which this detached-workspace e2e crate does not depend on.
fn percent_encode_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for byte in s.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'~' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn register_user(
    client: &reqwest::blocking::Client,
    base: &str,
    username: &str,
    password: &str,
    reg_token: &str,
) -> Result<()> {
    let resp = client
        .post(format!("{base}/_matrix/client/v3/register"))
        .json(&serde_json::json!({
            "username": username,
            "password": password,
            "auth": {"type": "m.login.registration_token", "token": reg_token},
        }))
        .send()
        .with_context(|| format!("POST /register for {username} failed"))?;
    if !resp.status().is_success() {
        bail!(
            "registering {username} on Conduit failed: {} / {}",
            resp.status(),
            resp.text().unwrap_or_default()
        );
    }
    Ok(())
}

/// Returns (access_token, user_id).
fn login_user(
    client: &reqwest::blocking::Client,
    base: &str,
    username: &str,
    password: &str,
) -> Result<(String, String)> {
    let resp = client
        .post(format!("{base}/_matrix/client/v3/login"))
        .json(&serde_json::json!({
            "type": "m.login.password",
            "identifier": {"type": "m.id.user", "user": username},
            "password": password,
        }))
        .send()
        .with_context(|| format!("POST /login for {username} failed"))?;
    if !resp.status().is_success() {
        bail!(
            "logging {username} in on Conduit failed: {} / {}",
            resp.status(),
            resp.text().unwrap_or_default()
        );
    }
    let body: serde_json::Value = resp.json().context("parsing /login response")?;
    let token = body["access_token"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("no access_token in /login response: {body:?}"))?
        .to_string();
    let user_id = body["user_id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("no user_id in /login response: {body:?}"))?
        .to_string();
    Ok((token, user_id))
}

fn create_room(client: &reqwest::blocking::Client, base: &str, token: &str) -> Result<String> {
    let resp = client
        .post(format!("{base}/_matrix/client/v3/createRoom"))
        .bearer_auth(token)
        .json(&serde_json::json!({}))
        .send()
        .context("POST /createRoom failed")?;
    if !resp.status().is_success() {
        bail!(
            "createRoom failed: {} / {}",
            resp.status(),
            resp.text().unwrap_or_default()
        );
    }
    let body: serde_json::Value = resp.json().context("parsing /createRoom response")?;
    body["room_id"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("no room_id in /createRoom response: {body:?}"))
}

fn invite_user(
    client: &reqwest::blocking::Client,
    base: &str,
    token: &str,
    room_id: &str,
    invitee: &str,
) -> Result<()> {
    let url = format!(
        "{base}/_matrix/client/v3/rooms/{}/invite",
        percent_encode_segment(room_id)
    );
    let resp = client
        .post(url)
        .bearer_auth(token)
        .json(&serde_json::json!({"user_id": invitee}))
        .send()
        .context("POST /invite failed")?;
    if !resp.status().is_success() {
        bail!(
            "inviting {invitee} to {room_id} failed: {} / {}",
            resp.status(),
            resp.text().unwrap_or_default()
        );
    }
    Ok(())
}

fn send_text(
    client: &reqwest::blocking::Client,
    base: &str,
    token: &str,
    room_id: &str,
    txn: &str,
    body_text: &str,
) -> Result<String> {
    let url = format!(
        "{base}/_matrix/client/v3/rooms/{}/send/m.room.message/{}",
        percent_encode_segment(room_id),
        percent_encode_segment(txn)
    );
    let resp = client
        .put(url)
        .bearer_auth(token)
        .json(&serde_json::json!({"msgtype": "m.text", "body": body_text}))
        .send()
        .context("PUT /send failed")?;
    if !resp.status().is_success() {
        bail!(
            "sending {body_text:?} to {room_id} failed: {} / {}",
            resp.status(),
            resp.text().unwrap_or_default()
        );
    }
    let body: serde_json::Value = resp.json().context("parsing /send response")?;
    body["event_id"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("no event_id in /send response: {body:?}"))
}

fn matrix_sync(
    client: &reqwest::blocking::Client,
    base: &str,
    token: &str,
    since: Option<&str>,
    timeout_ms: u64,
) -> Result<serde_json::Value> {
    let url = match since {
        Some(s) => format!(
            "{base}/_matrix/client/v3/sync?since={}&timeout={timeout_ms}",
            percent_encode_segment(s)
        ),
        None => format!("{base}/_matrix/client/v3/sync?timeout={timeout_ms}"),
    };
    let resp = client
        .get(url)
        .bearer_auth(token)
        .send()
        .context("GET /sync failed")?;
    if !resp.status().is_success() {
        bail!(
            "/sync failed: {} / {}",
            resp.status(),
            resp.text().unwrap_or_default()
        );
    }
    resp.json().context("parsing /sync response")
}

/// Repeatedly long-polls `/sync` (5s per call, well under `budget`) from
/// `cursor` onward, advancing `cursor` after every response, scanning
/// every joined room's timeline for an event `pred` accepts. Returns that
/// event. Used for both "did the bot join" (step 6) and "did the bot
/// reply" (step 7/8) -- the same shape, different predicates.
fn poll_sync_until(
    client: &reqwest::blocking::Client,
    base: &str,
    token: &str,
    cursor: &mut String,
    budget: Duration,
    mut pred: impl FnMut(&serde_json::Value) -> bool,
) -> Result<serde_json::Value> {
    let deadline = Instant::now() + budget;
    loop {
        let resp = matrix_sync(client, base, token, Some(cursor.as_str()), 5_000)?;
        if let Some(next) = resp["next_batch"].as_str() {
            *cursor = next.to_string();
        }
        if let Some(rooms) = resp["rooms"]["join"].as_object() {
            for room in rooms.values() {
                if let Some(events) = room["timeline"]["events"].as_array() {
                    for ev in events {
                        if pred(ev) {
                            return Ok(ev.clone());
                        }
                    }
                }
            }
        }
        if Instant::now() >= deadline {
            bail!("timed out after {budget:?} waiting for a matching /sync event");
        }
    }
}

// ---------- the test ----------

/// Deletes the three `quota_bucket` rows this test seeds below, on Drop so
/// it fires on a panic partway through too (same reasoning as
/// registry_authz_dod.rs's own `Cleanup`). Matters most for the
/// ANONYMOUS_PRINCIPAL row: it is GLOBAL (`channel_instance_id IS NULL`),
/// not scoped to this test's channel, so left behind it satisfies
/// `check_and_consume`'s (crates/coordinator/src/quota.rs) fail-closed
/// carve-out for every OTHER suite's anonymous turn too -- this suite runs
/// alphabetically before registry_authz_dod.rs, whose own DoD Step 7 relies
/// on that carve-out actually firing. Every op is `let _ =`: cleanup must
/// never itself panic or mask the real assertion failure.
struct QuotaCleanup {
    linked_user_id: String,
}

impl Drop for QuotaCleanup {
    fn drop(&mut self) {
        let _ = psql_scalar(&format!(
            "DELETE FROM quota_bucket WHERE channel_instance_id = '{MATRIX_CHANNEL_INSTANCE}' \
             AND kind = 'llm_turn'"
        ));
        // Follow-up fix (fu-batch item 6): scoped to the GLOBAL bucket this
        // test itself seeded (`channel_instance_id IS NULL`), mirroring
        // quota.rs's own lookup filter (`check_and_consume`'s
        // `principal_bucket` query) -- without it, this delete could also
        // remove a channel-scoped anonymous bucket some other concurrently
        // running suite seeded, which is not this test's row to clean up.
        let _ = psql_scalar(&format!(
            "DELETE FROM quota_bucket WHERE principal = '{ANONYMOUS_PRINCIPAL}' AND kind = 'llm_turn' \
             AND channel_instance_id IS NULL"
        ));
        if !self.linked_user_id.is_empty() {
            let _ = psql_scalar(&format!(
                "DELETE FROM quota_bucket WHERE principal = '{}' AND kind = 'llm_turn'",
                self.linked_user_id
            ));
        }
    }
}

/// The default `redact` power level is 50 and the bot has 0 in a room alice created, so redaction would be refused for a reason that
/// has nothing to do with the feature. Lower it to 0 (any member may redact) as alice, who created the room.
fn allow_member_redaction(
    client: &reqwest::blocking::Client,
    base: &str,
    token: &str,
    room_id: &str,
) -> Result<()> {
    let url = format!(
        "{base}/_matrix/client/v3/rooms/{}/state/m.room.power_levels/",
        percent_encode_segment(room_id)
    );
    let resp = client
        .get(&url)
        .bearer_auth(token)
        .send()
        .context("GET power_levels")?;
    if !resp.status().is_success() {
        bail!(
            "reading power_levels failed: {} / {}",
            resp.status(),
            resp.text().unwrap_or_default()
        );
    }
    let mut levels: serde_json::Value = resp.json().context("parsing power_levels")?;
    levels["redact"] = serde_json::json!(0);
    let put = client
        .put(&url)
        .bearer_auth(token)
        .json(&levels)
        .send()
        .context("PUT power_levels")?;
    if !put.status().is_success() {
        bail!(
            "lowering the redact power level failed: {} / {}",
            put.status(),
            put.text().unwrap_or_default()
        );
    }
    Ok(())
}

fn get_event(
    client: &reqwest::blocking::Client,
    base: &str,
    token: &str,
    room_id: &str,
    event_id: &str,
) -> Result<serde_json::Value> {
    let url = format!(
        "{base}/_matrix/client/v3/rooms/{}/event/{}",
        percent_encode_segment(room_id),
        percent_encode_segment(event_id)
    );
    let resp = client
        .get(url)
        .bearer_auth(token)
        .send()
        .context("GET event")?;
    if !resp.status().is_success() {
        bail!(
            "reading event {event_id} failed: {} / {}",
            resp.status(),
            resp.text().unwrap_or_default()
        );
    }
    resp.json().context("parsing event")
}

#[test]
fn a_real_matrix_homeserver_conversation_with_verified_senders() -> Result<()> {
    let _ring = broker_and_coordinator();

    // Unique per run (brief's own requirement): pid + millis, so two
    // back-to-back invocations of this binary (this task requires running
    // it twice) never collide on a Conduit username.
    let run = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis()
    );
    let alice_user = format!("alice-{run}");
    let bot_user = format!("bot-{run}");
    // NOT per-run-unique, unlike the Matrix usernames above: `seed-e2e-
    // fixture`'s own idempotent re-seed (crates/coordinator/src/bin/
    // kubeclaw-coordinator.rs) deletes the prior run's `user` row by this
    // exact username to cascade away its `identity` row -- the fixed
    // native identity (provider `channel:matrix-e2e`, subject `e2e-user`)
    // it also (re)inserts every run hits `identity`'s own primary key
    // `(provider, subject)` if a PRIOR run's now-orphaned row (under a
    // DIFFERENT stale username the current run's cleanup can't find) is
    // still sitting on that exact key. A stable name, matching every
    // other e2e seed helper's own convention, is what keeps that cleanup
    // actually idempotent across repeated runs (found live: a per-run
    // name here left exactly this orphan behind and broke the very next
    // run's seed with a duplicate-key error).
    let linked_username = "matrix-linked-user";
    let admin_username = "e2e-matrix-admin";
    const ALICE_PASSWORD: &str = "alice-pw-e2e";
    const BOT_PASSWORD: &str = "bot-pw-e2e";

    // ---------- 1. register + log in alice and the bot on the real Conduit ----------
    let conduit_pf = PortForward::start("conduit", 6167)?;
    let conduit_base = format!("http://127.0.0.1:{}", conduit_pf.local_port);
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(40))
        .build()?;
    let reg_token = conduit_registration_token()?;

    register_user(
        &client,
        &conduit_base,
        &alice_user,
        ALICE_PASSWORD,
        &reg_token,
    )?;
    register_user(&client, &conduit_base, &bot_user, BOT_PASSWORD, &reg_token)?;
    let (alice_token, alice_mxid) =
        login_user(&client, &conduit_base, &alice_user, ALICE_PASSWORD)?;
    let (bot_token, bot_mxid) = login_user(&client, &conduit_base, &bot_user, BOT_PASSWORD)?;
    assert!(
        alice_mxid.ends_with(&format!(":{CONDUIT_SERVER_NAME}")),
        "unexpected alice mxid: {alice_mxid}"
    );
    assert!(
        bot_mxid.ends_with(&format!(":{CONDUIT_SERVER_NAME}")),
        "unexpected bot mxid: {bot_mxid}"
    );

    // ---------- 2. the bot's real access token becomes the broker's secret ----------
    patch_secret_string("broker-credentials", "matrix-bot-token", &bot_token)
        .context("seeding the bot's access token into broker-credentials")?;
    // `restart_deployment_and_wait_stable`, not a bare `rollout restart` +
    // `rollout status`: fix round 1 (Important #1) -- `rollout status`
    // alone only guarantees the NEW broker pod is available, not that the
    // OLD one (still serving the stale, pre-patch `matrix-bot-token`) has
    // finished terminating. `bring_up_broker_and_coordinator` hit this
    // exact race first (support/mod.rs's own comment); this restart needed
    // the identical guard, not a weaker one, since a request racing the
    // old pod here would get proxied with the wrong bot credential.
    restart_deployment_and_wait_stable("broker", "app=broker")
        .context("restarting the broker after seeding matrix-bot-token")?;

    // ---------- 3. the channel_manifest + channel_instance, forced to matrix_event ----------
    //
    // Raw SQL, not `kubeclaw-admin registry put channel`: same reasoning as
    // identity.rs's own comment on its equivalent insert -- no admin
    // session exists yet at this point (one isn't created until section
    // 4/5 below, right before the channel-token mint), and PUT's schema
    // requires a fully populated `features` object where this row has
    // carried a bare `{}` since M2d Task 7 (nothing this suite reads from
    // it). Safe against the "never seed into a running coordinator's DB"
    // rule: `channel_manifest` is registry configuration read fresh per
    // request (`registry::get_channel`), not state a periodic health probe
    // flushes or reconciles.
    psql_scalar(&format!(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features, allowed_entries) \
         VALUES ('matrix', 'registry.example/kubeclaw-channel-matrix@sha256:{}', 'brokered', 'matrix_event', '{{}}'::jsonb, ARRAY['matrix-client']) \
         ON CONFLICT (type) DO UPDATE SET verification = 'matrix_event', allowed_entries = ARRAY['matrix-client']",
        "3".repeat(64)
    ))?;
    let channel_credential =
        seed_e2e_fixture_matrix_channel(MATRIX_CHANNEL_INSTANCE, linked_username)
            .context("seeding the matrix channel_instance fixture")?;
    // Belt-and-suspenders, same reasoning as identity.rs's own comment: the
    // pre-upsert above already wins on a fresh database, this just makes
    // that independent of statement ordering.
    psql_scalar("UPDATE channel_manifest SET verification = 'matrix_event' WHERE type = 'matrix'")?;

    let linked_user_id = psql_scalar(&format!(
        "SELECT id FROM \"user\" WHERE username = '{linked_username}'"
    ))?;
    if linked_user_id.is_empty() {
        bail!("HARNESS_BROKEN: seed-e2e-fixture did not create the link-target user {linked_username}");
    }
    let _quota_cleanup = QuotaCleanup {
        linked_user_id: linked_user_id.clone(),
    };

    // Quota buckets (crates/coordinator/src/quota.rs): the channel-scoped
    // bucket is REQUIRED for the pre-link (anonymous) turn to run at all --
    // `check_and_consume` fails closed for ANONYMOUS_PRINCIPAL when neither
    // its own bucket nor the channel's exists (ponytail's own doc comment
    // on that function). The two principal-scoped buckets below are this
    // test's chosen proxy for "which principal did this turn run as": no
    // turn/message/conversation row records a principal directly, and
    // `authz_audit.principal` is only ever written when `authorize()` is
    // called (a tool invocation) -- these plain-text "hello"/"again" turns
    // never call a tool, so that table stays empty for them. Quota
    // consumption is the only place in this schema a completed turn
    // leaves a principal-keyed mark, so it is what this test reads back.
    psql_scalar(&format!(
        "INSERT INTO quota_bucket (channel_instance_id, kind, tokens, capacity, refill_per_second, updated_at) \
         VALUES ('{MATRIX_CHANNEL_INSTANCE}', 'llm_turn', 10, 10, 1, now()) \
         ON CONFLICT (channel_instance_id, kind) WHERE principal IS NULL \
         DO UPDATE SET tokens = 10, capacity = 10, refill_per_second = 1, updated_at = now()"
    ))?;
    psql_scalar(&format!(
        "INSERT INTO quota_bucket (principal, kind, tokens, capacity, refill_per_second, updated_at) \
         VALUES ('{ANONYMOUS_PRINCIPAL}', 'llm_turn', 10, 10, 1, now()) \
         ON CONFLICT (principal, kind) WHERE channel_instance_id IS NULL \
         DO UPDATE SET tokens = 10, capacity = 10, refill_per_second = 1, updated_at = now()"
    ))?;
    psql_scalar(&format!(
        "INSERT INTO quota_bucket (principal, kind, tokens, capacity, refill_per_second, updated_at) \
         VALUES ('{linked_user_id}', 'llm_turn', 10, 10, 1, now()) \
         ON CONFLICT (principal, kind) WHERE channel_instance_id IS NULL \
         DO UPDATE SET tokens = 10, capacity = 10, refill_per_second = 1, updated_at = now()"
    ))?;

    // ---------- 4/5. the adapter's workload token + credentials Secret, then roll it out ----------
    //
    // `mint_channel_token_via_cli` (support/mod.rs) is the shared flow this
    // and `identity.rs` both drive; it returns the still-live admin session
    // (`admin_addr`/`admin_binary`/`admin_token`) alongside the token
    // because this test also needs that SAME session, reused rather than a
    // second login, to drive `link-identity` further down.
    let minted = mint_channel_token_via_cli(
        admin_username,
        "matrix-admin-pw-e2e",
        "matrix",
        "matrix-client",
        "channel-matrix",
    )
    .context("minting channel-matrix's token via channel-token mint")?;
    let workload_token = minted.token.clone();

    create_binary_secret_multi(
        "channel-matrix-credentials",
        &[
            ("credential", channel_credential.as_bytes()),
            ("token", workload_token.as_bytes()),
        ],
    )?;

    // The real bot mxid is substituted into the manifest text BEFORE the
    // one and only `kubectl apply` for this run, rather than applied with
    // the file's inert placeholder and patched in afterward with `kubectl
    // set env` -- a `set env` patch is a SECOND rollout, and this
    // Deployment's own `strategy: Recreate` (channel-matrix.yaml) only
    // protects against two generations overlapping; it does nothing about
    // a first generation that is briefly live with a bot mxid nothing on
    // the homeserver actually answers to. Substituting up front means the
    // adapter's `MATRIX_BOT_USER_ID` is correct from its very first
    // `/sync`, on every generation this run ever creates.
    let manifest_path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests/channel-matrix.yaml");
    let manifest_yaml = std::fs::read_to_string(&manifest_path)
        .with_context(|| format!("reading {manifest_path:?}"))?
        .replace(
            "@unset-until-e2e-run-sets-it:conduit.kubeclaw-e2e.svc.cluster.local",
            &bot_mxid,
        );
    kubectl_apply(&manifest_yaml).context("applying channel-matrix.yaml")?;
    wait_for_ready("channel-matrix")?;

    // ---------- 6. alice creates a room, invites the bot, waits for its join ----------
    let room_id = create_room(&client, &conduit_base, &alice_token)?;
    invite_user(&client, &conduit_base, &alice_token, &room_id, &bot_mxid)?;

    let baseline = matrix_sync(&client, &conduit_base, &alice_token, None, 0)
        .context("alice's initial /sync")?;
    let mut cursor = baseline["next_batch"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    if cursor.is_empty() {
        bail!("HARNESS_BROKEN: alice's initial /sync carried no next_batch");
    }

    poll_sync_until(
        &client,
        &conduit_base,
        &alice_token,
        &mut cursor,
        Duration::from_secs(60),
        |ev| {
            ev["type"] == "m.room.member"
                && ev["state_key"] == bot_mxid.as_str()
                && ev["content"]["membership"] == "join"
        },
    )
    .context("the bot never joined alice's room within 60s")?;

    // ---------- 7. alice sends "hello"; wait for the bot's echoed reply ----------
    let hello_event_id = send_text(
        &client,
        &conduit_base,
        &alice_token,
        &room_id,
        "txn-hello",
        "hello",
    )?;
    poll_sync_until(
        &client,
        &conduit_base,
        &alice_token,
        &mut cursor,
        Duration::from_secs(90),
        |ev| {
            ev["type"] == "m.room.message"
                && ev["sender"] == bot_mxid.as_str()
                && ev["content"]["body"] == "echo: hello"
        },
    )
    .context("the bot never replied to 'hello' within 90s")?;

    let inbound_after_hello = psql_scalar(&format!(
        "SELECT count(*) FROM inbound_seen WHERE channel_instance_id = '{MATRIX_CHANNEL_INSTANCE}'"
    ))?;
    assert_eq!(
        inbound_after_hello, "1",
        "exactly one inbound_seen row after alice's first message"
    );

    // Positive control for step 8's assertion below: before linking, the
    // turn ran as ANONYMOUS_PRINCIPAL, never the (already-seeded, not-yet-
    // linked) target user.
    let anon_tokens_after_hello = psql_scalar(&format!(
        "SELECT tokens FROM quota_bucket WHERE principal = '{ANONYMOUS_PRINCIPAL}' \
         AND kind = 'llm_turn' AND channel_instance_id IS NULL"
    ))?;
    let linked_tokens_after_hello = psql_scalar(&format!(
        "SELECT tokens FROM quota_bucket WHERE principal = '{linked_user_id}' \
         AND kind = 'llm_turn' AND channel_instance_id IS NULL"
    ))?;
    assert_eq!(
        anon_tokens_after_hello, "9",
        "the pre-link turn must consume the ANONYMOUS_PRINCIPAL's own quota bucket"
    );
    assert_eq!(
        linked_tokens_after_hello, "10",
        "the pre-link turn must NOT touch the link target's quota bucket"
    );

    // Restart the adapter mid-conversation: its next `/sync` is a fresh
    // initial sync (`timeout=0`, reference/channel-matrix's own
    // `initial_sync_url`) over a room it is already joined to (join state
    // lives on the homeserver, not in the adapter's own memory) -- which
    // re-delivers "hello" from the room's timeline backlog. Proves dedupe
    // (M7, migration 0015_inbound_seen.sql) holds under exactly the
    // replay it exists for, not merely that a coincidental message count
    // happens to match.
    kubectl(&[
        "-n",
        NAMESPACE,
        "rollout",
        "restart",
        "deployment/channel-matrix",
    ])
    .context("restarting channel-matrix to force a replay of its initial sync")?;
    wait_for_ready("channel-matrix")?;
    // Fix round 1 (quality review, Important #2): wait for POSITIVE
    // evidence the restarted adapter actually re-forwarded "hello" --
    // its own `event_id=...` log line -- rather than a fixed sleep that
    // can (on a slow cluster) read `inbound_seen` before the replay has
    // even happened, passing vacuously. `channel-matrix.yaml`'s own
    // `strategy: Recreate` means this is a genuinely fresh pod with no
    // log history of its own, so finding `hello_event_id` in ITS logs is
    // unambiguous evidence of a replay, not a stale line surviving from
    // the original send.
    wait_for_log_line("channel-matrix", &hello_event_id, Duration::from_secs(30)).context(
        "the restarted adapter never re-forwarded 'hello' -- can't prove dedupe held under a \
         real replay, not just a passing message count",
    )?;
    let inbound_after_restart = psql_scalar(&format!(
        "SELECT count(*) FROM inbound_seen WHERE channel_instance_id = '{MATRIX_CHANNEL_INSTANCE}'"
    ))?;
    assert_eq!(
        inbound_after_restart, "1",
        "the adapter's post-restart initial sync replayed 'hello' (confirmed via its log line \
         above), and it must have been deduped, not started as a second turn"
    );

    // ---------- 8. link alice's mxid to the seeded user, then "again" ----------
    //
    // `minted.admin_binary`/`minted.admin_addr`/`minted.admin_token` are the
    // same admin session the channel-token mint above already established
    // -- no second login.
    let (ok, _stdout, stderr) = run_admin_cli(
        &minted.admin_binary,
        &minted.admin_addr,
        &[
            "link-identity",
            "--provider",
            &format!("channel:{MATRIX_CHANNEL_INSTANCE}"),
            "--subject",
            &alice_mxid,
            "--username",
            linked_username,
            "--token",
            &minted.admin_token,
        ],
        None,
    )?;
    if !ok {
        bail!("kubeclaw-admin link-identity failed: {stderr}");
    }

    let again_event_id = send_text(
        &client,
        &conduit_base,
        &alice_token,
        &room_id,
        "txn-again",
        "again",
    )?;
    poll_sync_until(
        &client,
        &conduit_base,
        &alice_token,
        &mut cursor,
        Duration::from_secs(90),
        |ev| {
            ev["type"] == "m.room.message"
                && ev["sender"] == bot_mxid.as_str()
                && ev["content"]["body"] == "echo: again"
        },
    )
    .context("the bot never replied to 'again' within 90s")?;

    // The claim under test: the newest turn ran as the LINKED user, not
    // anonymous -- the linked user's own quota bucket must have been
    // consumed, and the anonymous bucket must be unchanged from its
    // post-"hello" value (proving this specific turn did not also run as
    // anonymous).
    let anon_tokens_after_again = psql_scalar(&format!(
        "SELECT tokens FROM quota_bucket WHERE principal = '{ANONYMOUS_PRINCIPAL}' \
         AND kind = 'llm_turn' AND channel_instance_id IS NULL"
    ))?;
    let linked_tokens_after_again = psql_scalar(&format!(
        "SELECT tokens FROM quota_bucket WHERE principal = '{linked_user_id}' \
         AND kind = 'llm_turn' AND channel_instance_id IS NULL"
    ))?;
    assert_eq!(
        linked_tokens_after_again, "9",
        "the post-link turn must run as the linked user (its quota bucket must be consumed)"
    );
    assert_eq!(
        anon_tokens_after_again, "9",
        "the post-link turn must NOT run as anonymous (that bucket must stay at its post-'hello' value)"
    );

    // ---------- 10. no duplicates, despite the mid-test adapter restart ----------
    let inbound_final = psql_scalar(&format!(
        "SELECT count(*) FROM inbound_seen WHERE channel_instance_id = '{MATRIX_CHANNEL_INSTANCE}'"
    ))?;
    assert_eq!(
        inbound_final, "2",
        "exactly two distinct messages alice sent, no duplicates despite the mid-test adapter restart"
    );

    // Fix round 1 (spec review #3): the dedupe keys themselves must be the
    // REAL, homeserver-issued Matrix event ids `/send` returned -- proving
    // `dedupe_key` (crates/coordinator/src/channel/mod.rs's `dedupe_key`,
    // M2d spec §4 M7) came from the coordinator's own VERIFIED event,
    // never the adapter's `idempotency_key` claim (`to_inbound` sets both
    // to the same event_id, so this doesn't distinguish those two by
    // itself -- but it does rule out a dedupe key that's an adapter-
    // invented value, a txn id, or anything else structurally different
    // from what Conduit actually assigned).
    let dedupe_keys = psql_scalar(&format!(
        "SELECT string_agg(dedupe_key, ',' ORDER BY dedupe_key) FROM inbound_seen \
         WHERE channel_instance_id = '{MATRIX_CHANNEL_INSTANCE}'"
    ))?;
    let mut observed: Vec<&str> = dedupe_keys.split(',').collect();
    observed.sort_unstable();
    let mut expected = vec![hello_event_id.as_str(), again_event_id.as_str()];
    expected.sort_unstable();
    assert_eq!(
        observed, expected,
        "inbound_seen's dedupe keys must be exactly the two real Matrix event ids /send \
         returned, not the adapter's own idempotency_key or anything else"
    );

    // ---------- 11. redaction of a `/secret` message (docs/specs/2026-10-10-v2-secret-backends.md §5.3) ----------
    //
    // Alice is linked by now, the room is not a DIRECT conversation (this adapter sends conversation_kind 0), so the coordinator
    // consumes the message, answers "Not stored ...", and asks the adapter (which declared `redaction`) to redact the event.
    // Redaction is best effort and never gates storage; it is the only thing that removes the pasted text from the room.
    const CANARY: &str = "sk-matrix-redaction-canary-7d41";
    allow_member_redaction(&client, &conduit_base, &alice_token, &room_id)?;
    let fake_llm_pf = PortForward::start("fake-llm", 8080)?;
    let llm_calls_before = fake_llm_call_list(fake_llm_pf.local_port)?.len();

    let secret_event_id = send_text(
        &client,
        &conduit_base,
        &alice_token,
        &room_id,
        "txn-secret",
        &format!("/secret acme {CANARY}"),
    )?;
    poll_sync_until(
        &client,
        &conduit_base,
        &alice_token,
        &mut cursor,
        Duration::from_secs(90),
        |ev| {
            ev["type"] == "m.room.message"
                && ev["sender"] == bot_mxid.as_str()
                && ev["content"]["body"]
                    .as_str()
                    .is_some_and(|b| b.contains("Not stored"))
        },
    )
    .context("the bot never answered the /secret message with a refusal within 90s")?;

    // Positive control for the redaction check: an ordinary event of the same room still reads back WITH its body through the same
    // call, so a missing body below is the redaction, not something get_event does to every event.
    let control = get_event(
        &client,
        &conduit_base,
        &alice_token,
        &room_id,
        &hello_event_id,
    )?;
    assert!(
        control["content"]["body"]
            .as_str()
            .is_some_and(|b| !b.is_empty()),
        "control: an unredacted event must keep its body: {control}"
    );
    wait_until(
        "the /secret message to be redacted",
        Duration::from_secs(60),
        Duration::from_secs(1),
        || {
            let ev = get_event(
                &client,
                &conduit_base,
                &alice_token,
                &room_id,
                &secret_event_id,
            )?;
            Ok(ev["content"].get("body").is_none().then_some(()))
        },
        || "the event still carries its body".to_string(),
    )?;

    assert_eq!(
        fake_llm_call_list(fake_llm_pf.local_port)?.len(),
        llm_calls_before,
        "a consumed /secret message must never start a model turn"
    );
    assert_absent_from_postgres(CANARY)?;
    assert_absent_from_logs(CANARY, &["coordinator"])?;

    Ok(())
}

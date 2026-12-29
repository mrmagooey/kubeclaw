// e2e/tests/capability_notices.rs
//
// Capability notices (docs/specs/2026-12-27-v2-capability-notices.md), end to end on a cluster. A user switches notices on for a
// capability with the pre-model `/notices on echo` command in a direct conversation; the capability then sends a short plain-text
// notice with its own service token (`POST /v1/notices`, driven both through capability-echo's test-only `send_notice` tool and as a
// raw gateway call), and the hook-notice worker delivers it as an unsolicited End on the next tick: read back from channel-http's
// `/unsolicited`. The worker's tick is the overlay's test-only KUBECLAW_HOOK_NOTICE_TICK_SECS (support::ticks; production 10 s);
// arrivals are polled, and every "nothing more arrives" check waits `ticks::hook_notice_settle()`, never a hard-coded number of
// seconds.
//
// The capability is `echo`, registered through the seed CLI with `uses.notices: true`, so every wire text reads `echo: <text>`.
// "Direct" is the adapter's own claim: the test vehicle of channel-http takes a `kind` field (`direct` | `group`) and sends it as the
// conversation kind. The off case needs the user to speak while the destination adapter is down, so it links a second channel
// instance's sender to the same user and sends `/notices off echo` there.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` with the coordinator and capability-echo images rebuilt from this branch
// (`bash e2e/build-images.sh --load kubeclaw-e2e`), and must run with `--test-threads=1`.
mod support;

use std::sync::Mutex;
use std::time::Duration;

use anyhow::{anyhow, bail, ensure, Context, Result};
use serde_json::{json, Value};
use support::*;

const ECHO_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";
const DIGEST: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
const ADMIN: &str = "cn-admin";
const ADMIN_PASSWORD: &str = "correct-horse-battery-cn-e2e";
/// The destination instance and its user, and the second instance whose sender is linked to the same user.
const A: &str = "cn-a";
const A_USER: &str = "cn-a-user";
const B: &str = "cn-b";
const B_USER: &str = "cn-b-user";
const B_SENDER: &str = "cn-b-sender";
/// The native identity the seed gives the user of instance A.
const NATIVE: &str = "e2e-user";
const USES_NOTICES: &str = r#"echo:{"notices":true}"#;
/// The Secret that hands the echo pod its own service token (read by `send_notice` from the pod environment).
const TOKEN_SECRET: &str = "echo-service-token";

const OFF_ECHO: &str = "Notices from echo are off.";
const REFUSED_NOT_DIRECT: &str = "Turn notices on in a direct conversation with me.";
const REFUSED_LIST_NOT_DIRECT: &str = "Ask me in a direct conversation.";
const REFUSED_NAME: &str =
    "Notices from that name cannot be turned on. Check the name, or ask an operator.";

static SERIAL: Mutex<()> = Mutex::new(());

/// Two whole worker ticks plus margin: after this long a notice that was going to arrive has arrived. Only for "nothing more arrives"
/// checks; an arrival is polled (`wait_for_notice`).
fn settle() {
    std::thread::sleep(ticks::hook_notice_settle());
}

fn echo_ready() -> Result<()> {
    if wait_for_deployment("capability-echo", Duration::from_secs(120)) != RolloutOutcome::Ready {
        bail!("HARNESS_BROKEN: deployment/capability-echo never became Ready");
    }
    Ok(())
}

fn count_of(adapter: &ChannelHttpProcess, text: &str) -> Result<usize> {
    Ok(adapter
        .unsolicited()?
        .iter()
        .filter(|e| e["text"].as_str() == Some(text))
        .count())
}

/// Waits until `/unsolicited` holds at least `n` Ends whose text is exactly `text`.
fn wait_for_notice(adapter: &ChannelHttpProcess, text: &str, n: usize) -> Result<()> {
    wait_until(
        &format!("{n} unsolicited End(s) reading {text:?}"),
        Duration::from_secs(120),
        ticks::TICK_POLL,
        || Ok((count_of(adapter, text)? >= n).then_some(())),
        || {
            format!(
                "{:?}",
                adapter
                    .unsolicited()
                    .map(|v| v.iter().map(|e| e["text"].clone()).collect::<Vec<_>>())
            )
        },
    )
}

fn audit_high_water() -> Result<i64> {
    psql_scalar("SELECT coalesce(max(id), 0) FROM authz_audit")?
        .parse()
        .context("max(authz_audit.id)")
}

/// Rows after `hw` for `resource` with this reason and verdict (verb invoke).
fn audit_count(hw: i64, resource: &str, reason: &str, verdict: &str) -> Result<i64> {
    psql_scalar(&format!(
        "SELECT count(*) FROM authz_audit WHERE id > {hw} AND resource = '{resource}' AND reason = '{reason}' \
         AND verdict = '{verdict}' AND verb = 'invoke'"
    ))?
    .parse()
    .context("audit count")
}

/// Every audit row since `hw` whose resource starts with `notice`: `notice:<cap>`, `notice-grant:<cap>` and `notice-probe:<cap>`.
fn notice_audit_rows(hw: i64) -> Result<i64> {
    psql_scalar(&format!(
        "SELECT count(*) FROM authz_audit WHERE id > {hw} AND resource LIKE 'notice%'"
    ))?
    .parse()
    .context("notice audit rows")
}

/// The End texts stored for one conversation of the adapter (`GET /v1/conversations/{ref}/inbox`; reading clears it).
fn inbox_texts(adapter: &ChannelHttpProcess, conv: &str) -> Result<Vec<String>> {
    let resp = reqwest::blocking::Client::new()
        .get(format!(
            "http://{}/v1/conversations/{conv}/inbox",
            adapter.http_addr
        ))
        .timeout(Duration::from_secs(10))
        .send()
        .context("GET the inbox")?;
    let v: Value = resp.json().context("the inbox body")?;
    Ok(v["ends"]
        .as_array()
        .ok_or_else(|| anyhow!("no ends array in {v}"))?
        .iter()
        .filter_map(|e| e["text"].as_str().map(str::to_string))
        .collect())
}

/// Message rows of any conversation holding `needle`.
fn rows_anywhere(needle: &str) -> Result<i64> {
    psql_scalar(&format!(
        "SELECT count(*) FROM message WHERE content::text LIKE '%{needle}%'"
    ))?
    .parse()
    .context("rows anywhere")
}

fn rows_containing(conv: &str, needle: &str) -> Result<i64> {
    psql_scalar(&format!(
        "SELECT count(*) FROM message m JOIN conversation c ON c.id = m.conversation_id \
         WHERE c.conversation_ref = '{conv}' AND m.content::text LIKE '%{needle}%'"
    ))?
    .parse()
    .context("rows containing")
}

/// The `on` reply: the fixed text with a ten character date.
fn assert_on_new(reply: &str) {
    let head = "Notices from echo are on. It may now send you short messages in this conversation without you writing first, and may start at once. This lasts until ";
    let tail = " (UTC). Send /notices on echo again to renew it, or /notices off echo to stop.";
    assert!(
        reply.starts_with(head) && reply.ends_with(tail),
        "the first grant reads the fixed text: {reply:?}"
    );
    assert_eq!(
        reply.len(),
        head.len() + 10 + tail.len(),
        "a YYYY-MM-DD date sits between: {reply:?}"
    );
}

fn assert_on_moved(reply: &str) {
    let head = "Notices from echo now go to this conversation, and the one you chose before is replaced. The time starts again and ends on ";
    let tail = " (UTC). Send /notices off echo to stop.";
    assert!(
        reply.starts_with(head) && reply.ends_with(tail),
        "a grant from another conversation reads the moved text: {reply:?}"
    );
}

fn assert_on_renewed(reply: &str) {
    let head = "Notices from echo were already on in this conversation. They now last until ";
    let tail = " (UTC). Send /notices off echo to stop.";
    assert!(
        reply.starts_with(head) && reply.ends_with(tail),
        "a repeated grant reads the renewed text: {reply:?}"
    );
}

/// One cluster world per test: instance A with its user (granted `capability:echo` unless the test says otherwise), echo registered with
/// `uses.notices`, the adapter of A, a broker port-forward for raw gateway calls and echo's service token. Field order is drop order:
/// the adapters stop before their port-forward; `Drop` sweeps the rows last.
struct World {
    adapter: Option<ChannelHttpProcess>,
    adapter_b: Option<ChannelHttpProcess>,
    admin: AdminSession,
    broker_pf: PortForward,
    coord_pf: PortForward,
    credential_file: std::path::PathBuf,
    credential_file_b: Option<std::path::PathBuf>,
    binary: std::path::PathBuf,
    svc_echo: String,
    principal: String,
    pod_token: bool,
    _serial: std::sync::MutexGuard<'static, ()>,
}

impl World {
    /// `pod_token`: also hand the echo pod its service token (a Secret and a restart), so its `send_notice` tool works.
    fn new(pod_token: bool) -> Result<World> {
        World::with_grants(pod_token, &["capability:echo"])
    }

    fn with_grants(pod_token: bool, grants: &[&str]) -> Result<World> {
        let serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
        ensure_control_plane()?;
        ticks::ensure_overlay_ticks()?;
        echo_ready()?;
        let _ring = shared_ring();
        let admin = admin_session(ADMIN, ADMIN_PASSWORD)?;
        World::sweep();
        let credential = seed_e2e_fixture_with_capability_and(
            A,
            A_USER,
            grants,
            &[("echo", ECHO_ENDPOINT, &[])],
            &["--capability-uses", USES_NOTICES],
        )?;
        let principal = psql_scalar(&format!(
            "SELECT id FROM \"user\" WHERE username = '{A_USER}'"
        ))?;
        ensure!(
            principal.len() == 36,
            "the seeded user's id is a uuid: {principal:?}"
        );
        let svc_echo = mint_service_token(&admin, "echo")?;
        if pod_token {
            // The echo pod reads its own service token from this Secret (an optional env source, read at start): create it, restart.
            kubectl_apply(&format!(
                "apiVersion: v1\nkind: Secret\nmetadata:\n  name: {TOKEN_SECRET}\ntype: Opaque\nstringData:\n  token: \"{svc_echo}\"\n"
            ))?;
            kubectl(&[
                "-n",
                NAMESPACE,
                "rollout",
                "restart",
                "deployment/capability-echo",
            ])?;
            ensure!(
                wait_for_deployment("capability-echo", Duration::from_secs(180))
                    == RolloutOutcome::Ready,
                "HARNESS_BROKEN: deployment/capability-echo did not become Ready after the restart"
            );
            ticks::wait_capability_reachable(&admin, "echo")?;
        }
        let credential_file = write_temp_credential("cn-a", &credential);
        let binary = channel_http_binary()?;
        let coord_pf = PortForward::start("coordinator", 9000)?;
        let adapter = ChannelHttpProcess::start(
            &binary,
            &format!("http://127.0.0.1:{}", coord_pf.local_port),
            A,
            &credential_file,
        )?;
        Ok(World {
            adapter: Some(adapter),
            adapter_b: None,
            admin,
            broker_pf: PortForward::start("broker", 8443)?,
            coord_pf,
            credential_file,
            credential_file_b: None,
            binary,
            svc_echo,
            principal,
            pod_token,
            _serial: serial,
        })
    }

    fn sweep() {
        for sql in [
            format!(
                "DELETE FROM notice_grant WHERE channel_instance IN ('{A}', '{B}') \
                 OR principal IN (SELECT id FROM \"user\" WHERE username IN ('{A_USER}', '{B_USER}'))"
            ),
            format!("DELETE FROM hook_notice WHERE channel_instance IN ('{A}', '{B}')"),
            format!("DELETE FROM conversation WHERE channel_instance_id IN ('{A}', '{B}')"),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("capability_notices cleanup failed ({sql}): {e:#}");
            }
        }
    }

    fn adapter(&self) -> Result<&ChannelHttpProcess> {
        self.adapter
            .as_ref()
            .ok_or_else(|| anyhow!("the adapter is stopped in this test"))
    }

    fn stop_adapter(&mut self) {
        self.adapter = None; // Drop kills the process
                             // Give the coordinator time to see the stream close (there is no admin surface for "has a session"), so the worker cannot hand a
                             // notice to a session that is already dead and mark it sent.
        std::thread::sleep(Duration::from_secs(3));
    }

    fn restart_adapter(&mut self) -> Result<()> {
        self.adapter = None;
        self.adapter = Some(ChannelHttpProcess::start(
            &self.binary,
            &format!("http://127.0.0.1:{}", self.coord_pf.local_port),
            A,
            &self.credential_file,
        )?);
        Ok(())
    }

    /// Instance B with an adapter, whose sender `B_SENDER` is linked to the user of instance A.
    fn start_b(&mut self) -> Result<()> {
        let credential = seed_e2e_fixture_with_capability_and(
            B,
            B_USER,
            &[],
            &[("echo", ECHO_ENDPOINT, &[])],
            &["--capability-uses", USES_NOTICES],
        )?;
        self.admin_ok(&[
            "link-identity",
            "--provider",
            &format!("channel:{B}"),
            "--subject",
            B_SENDER,
            "--username",
            A_USER,
        ])?;
        let file = write_temp_credential("cn-b", &credential);
        self.adapter_b = Some(ChannelHttpProcess::start(
            &self.binary,
            &format!("http://127.0.0.1:{}", self.coord_pf.local_port),
            B,
            &file,
        )?);
        self.credential_file_b = Some(file);
        Ok(())
    }

    fn admin_ok(&self, args: &[&str]) -> Result<String> {
        let mut full = args.to_vec();
        full.extend(["--token", &self.admin.token]);
        let (ok, out, err) = run_admin_cli(&self.admin.binary, &self.admin.addr, &full, None)?;
        ensure!(ok, "kubeclaw-admin {args:?} failed: {err}");
        Ok(out)
    }

    /// One message on instance A as the seeded user; the final event's text. `kind` is the conversation kind the adapter claims.
    fn say_kind(&self, conv: &str, text: &str, kind: Option<&str>) -> Result<String> {
        say_on(self.adapter()?, NATIVE, conv, text, kind)
    }

    /// `text` in a direct conversation.
    fn direct(&self, conv: &str, text: &str) -> Result<String> {
        self.say_kind(conv, text, Some("direct"))
    }

    /// `POST /v1/notices` through the broker's gateway route with echo's service token: (status, retry-after, body).
    fn post_notice(&self, body: &Value) -> Result<(u16, Option<String>, String)> {
        let resp = reqwest::blocking::Client::new()
            .post(format!(
                "http://127.0.0.1:{}/kubeclaw-gateway/v1/notices",
                self.broker_pf.local_port
            ))
            .header("x-kubeclaw-delegation", &self.svc_echo)
            .json(body)
            .timeout(Duration::from_secs(30))
            .send()
            .context("POST /v1/notices through the broker")?;
        let status = resp.status().as_u16();
        let retry_after = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        Ok((
            status,
            retry_after,
            resp.text().context("reading the /v1/notices body")?,
        ))
    }

    /// A notice for the seeded user with this text and no dedupe key.
    fn send(&self, text: &str) -> Result<(u16, Option<String>, String)> {
        self.post_notice(&json!({"principal": self.principal, "text": text}))
    }

    /// One model turn in a fresh conversation calling echo's `send_notice`: the conversation and the final event's reply text
    /// (`tool result received: <the tool's text>`).
    fn call_send_notice(&self, text: &str) -> Result<(String, String)> {
        let conv = unique("cn-call");
        let args = json!({"principal": self.principal, "text": text});
        let event = self.adapter()?.say_done(
            NATIVE,
            &conv,
            &format!("CALL_TOOL:echo__send_notice:{args}"),
            &unique("cn-key"),
        )?;
        let text = event["text"]
            .as_str()
            .ok_or_else(|| anyhow!("no reply text in {event}"))?
            .to_string();
        Ok((conv, text))
    }

    fn grants(&self, filter: &str) -> Result<i64> {
        psql_scalar(&format!(
            "SELECT count(*) FROM notice_grant WHERE principal = '{}' AND {filter}",
            self.principal
        ))?
        .parse()
        .context("notice_grant count")
    }

    fn notice_rows(&self, filter: &str) -> Result<i64> {
        psql_scalar(&format!(
            "SELECT count(*) FROM hook_notice WHERE channel_instance = '{A}' AND {filter}"
        ))?
        .parse()
        .context("hook_notice count")
    }

    fn conversation_id(&self, conv: &str) -> Result<String> {
        let id = psql_scalar(&format!("SELECT id FROM conversation WHERE channel_instance_id = '{A}' AND conversation_ref = '{conv}'"))?;
        ensure!(
            id.len() == 36,
            "exactly one conversation {conv} expected, got {id:?}"
        );
        Ok(id)
    }
}

impl Drop for World {
    fn drop(&mut self) {
        self.adapter = None;
        self.adapter_b = None;
        if self.pod_token {
            if let Err(e) = kubectl(&[
                "-n",
                NAMESPACE,
                "delete",
                "secret",
                TOKEN_SECRET,
                "--ignore-not-found",
            ]) {
                eprintln!("capability_notices cleanup failed (delete secret): {e:#}");
            }
        }
        for f in std::iter::once(&self.credential_file).chain(self.credential_file_b.iter()) {
            let _ = std::fs::remove_file(f);
        }
        World::sweep();
    }
}

const A_USER_PASSWORD: &str = "cn-a-user-password-1";
const B_USER_PASSWORD: &str = "cn-b-user-password-1";

/// One call of the notice grants API on the admin listener with a user's session token: (status, body text).
fn grants_api(
    base: &str,
    token: &str,
    method: reqwest::Method,
    path: &str,
) -> Result<(u16, String)> {
    let resp = reqwest::blocking::Client::new()
        .request(method, format!("{base}{path}"))
        .bearer_auth(token)
        .timeout(Duration::from_secs(30))
        .send()
        .with_context(|| format!("{path} on the admin listener"))?;
    let status = resp.status().as_u16();
    Ok((status, resp.text().context("reading the grants body")?))
}

/// `GET /v1/notice-grants`: the `items` array of a 200 page whose `next_cursor` is null.
fn list_grants(base: &str, token: &str) -> Result<Vec<Value>> {
    let (status, body) = grants_api(base, token, reqwest::Method::GET, "/v1/notice-grants")?;
    ensure!(
        status == 200,
        "GET /v1/notice-grants answered {status}: {body}"
    );
    let page: Value = serde_json::from_str(&body).with_context(|| format!("page body: {body}"))?;
    ensure!(page["next_cursor"].is_null(), "one page only: {page}");
    Ok(page["items"]
        .as_array()
        .ok_or_else(|| anyhow!("no items array in {page}"))?
        .clone())
}

/// `DELETE <path>` expecting the empty `204`.
fn delete_grants(base: &str, token: &str, path: &str) -> Result<()> {
    let (status, body) = grants_api(base, token, reqwest::Method::DELETE, path)?;
    ensure!(
        (status, body.as_str()) == (204, ""),
        "DELETE {path} answered {status}: {body}"
    );
    Ok(())
}

impl World {
    /// A login session of `user` on the admin listener (a local password is set first; the fixture user has none).
    fn user_session(&self, user: &str, password: &str) -> Result<String> {
        ha::set_local_password(&self.admin, user, password)?;
        ha::login_local(&self.admin.addr, user, password)
    }

    /// A second user with no link to instance A and no grant of any kind: its own session on the admin listener.
    fn second_user_session(&self) -> Result<String> {
        seed_e2e_fixture_with_capability_and(B, B_USER, &[], &[], &[])?;
        self.user_session(B_USER, B_USER_PASSWORD)
    }
}

/// POST /message on `adapter` with an optional conversation kind; the final event's text. An error reply (a refusal) is shown as its text.
fn say_on(
    adapter: &ChannelHttpProcess,
    user: &str,
    conv: &str,
    text: &str,
    kind: Option<&str>,
) -> Result<String> {
    let mut body = json!({"user": user, "conversation": conv, "text": text, "idempotency_key": unique("cn-key")});
    if let Some(kind) = kind {
        body["kind"] = json!(kind);
    }
    let resp = reqwest::blocking::Client::new()
        .post(format!("http://{}/message", adapter.http_addr))
        .json(&body)
        .timeout(Duration::from_secs(60))
        .send()
        .context("POST /message")?;
    Ok(final_event(resp)?["text"]
        .as_str()
        .unwrap_or_default()
        .to_string())
}

/// `/notices on echo` in a direct conversation, then echo's `send_notice` tool: the notice reaches the granted conversation after one
/// tick, exactly once, never the model and never a message row, and the two audit rows exist.
#[test]
fn grant_then_send_delivers_to_the_granted_conversation() -> Result<()> {
    let w = World::new(true)?;
    let fake_llm = PortForward::start("fake-llm", 8080)?;
    let hw = audit_high_water()?;
    let grant_conv = unique("cn-conv");
    assert_on_new(&w.direct(&grant_conv, "/notices on echo")?);
    assert_eq!(w.grants("capability = 'echo'")?, 1);
    assert_eq!(
        rows_containing(&grant_conv, "notices on")?,
        0,
        "the command is consumed before the model: no message row"
    );

    let text = unique("cn-ping");
    let wire = format!("echo: {text}");
    let chat_calls = || -> Result<usize> {
        Ok(fake_llm_call_list(fake_llm.local_port)?
            .iter()
            .filter(|c| c["path"].as_str() == Some("/v1/chat/completions"))
            .count())
    };
    let (call_conv, answer) = w.call_send_notice(&text)?;
    assert_eq!(
        answer, "tool result received: queued",
        "echo's send_notice answers queued"
    );
    let calls_after_turn = chat_calls()?;

    assert_eq!(
        psql_scalar(&format!(
            "SELECT conversation_ref FROM hook_notice WHERE principal = '{}' AND hook = 'direct'",
            w.principal
        ))?,
        grant_conv,
        "the queued row is addressed to the granted conversation, not the one that asked for the send"
    );

    wait_for_notice(w.adapter()?, &wire, 1)?;
    settle();
    assert_eq!(count_of(w.adapter()?, &wire)?, 1, "delivered once");
    assert_eq!(
        inbox_texts(w.adapter()?, &grant_conv)?,
        vec![wire.clone()],
        "the End arrived in the granted conversation's inbox"
    );
    assert!(
        inbox_texts(w.adapter()?, &call_conv)?.is_empty(),
        "and not in the conversation that asked for the send"
    );
    assert_eq!(
        chat_calls()?,
        calls_after_turn,
        "delivering the notice made no model request"
    );
    // positive control: the query does find this test's own rows (the user's message that asked for the send holds the text)
    assert!(
        rows_containing(&call_conv, &text)? >= 1,
        "rows_containing finds the user's own message"
    );
    assert_eq!(rows_anywhere(&wire)?, 0, "the notice is in no message row");

    assert_eq!(audit_count(hw, "notice:echo", "notice_queued", "allow")?, 1);
    assert_eq!(
        audit_count(hw, "notice-grant:echo", "notice_granted", "allow")?,
        1
    );
    Ok(())
}

/// Without a grant the capability's send is the empty 404, which echo's tool reports as `not_granted`: nothing is queued or audited.
#[test]
fn without_a_grant_the_send_is_not_granted() -> Result<()> {
    let w = World::new(true)?;
    let hw = audit_high_water()?;
    let (_conv, answer) = w.call_send_notice("never delivered")?;
    assert_eq!(
        answer, "tool result received: not_granted",
        "echo's send_notice reports not_granted"
    );
    let (status, _retry, body) = w.send("never delivered")?;
    assert_eq!(
        (status, body.as_str()),
        (404, ""),
        "the raw answer is an empty 404"
    );
    assert_eq!(w.notice_rows("true")?, 0, "nothing was queued");
    assert_eq!(
        notice_audit_rows(hw)?,
        0,
        "a refusal writes no audit row of any notice resource"
    );
    settle();
    assert_eq!(count_of(w.adapter()?, "echo: never delivered")?, 0);
    Ok(())
}

/// `/notices off echo` deletes the grant and the notices still queued for it: a notice queued while the destination adapter is stopped is
/// gone, and nothing arrives when the adapter reconnects. The user speaks on a second instance, because the first is down.
#[test]
fn off_stops_sends_and_deletes_queued_rows() -> Result<()> {
    let mut w = World::new(false)?;
    w.start_b()?;
    let hw = audit_high_water()?;
    assert_on_new(&w.direct(&unique("cn-conv"), "/notices on echo")?);
    w.stop_adapter();

    let text = unique("cn-queued");
    let wire = format!("echo: {text}");
    let (status, _retry, body) = w.send(&text)?;
    assert_eq!(
        (status, body.as_str()),
        (202, r#"{"status":"queued"}"#),
        "queued while the adapter is down"
    );
    assert_eq!(
        w.notice_rows("sent_at IS NULL AND hook = 'direct'")?,
        1,
        "one unsent direct row"
    );
    settle();
    assert_eq!(
        w.notice_rows("sent_at IS NULL")?,
        1,
        "nothing is sent while no adapter is attached"
    );

    let reply = say_on(
        w.adapter_b
            .as_ref()
            .ok_or_else(|| anyhow!("no adapter on B"))?,
        B_SENDER,
        &unique("cn-conv-b"),
        "/notices off echo",
        None,
    )?;
    assert_eq!(
        reply, OFF_ECHO,
        "the same user turns notices off from another instance"
    );
    assert_eq!(w.grants("true")?, 0, "the grant is gone");
    assert_eq!(
        audit_count(hw, "notice-grant:echo", "notice_revoked", "allow")?,
        1
    );

    // The command leaves queued rows alone; the worker deletes the row the next time it handles the instance, which needs a live session.
    w.restart_adapter()?;
    wait_until(
        "the worker drops the queued direct row",
        Duration::from_secs(120),
        ticks::TICK_POLL,
        || Ok((w.notice_rows("true")? == 0).then_some(())),
        || format!("rows left: {:?}", w.notice_rows("true")),
    )?;
    settle();
    assert_eq!(
        count_of(w.adapter()?, &wire)?,
        0,
        "nothing arrives on reconnect"
    );
    let (status, _retry, body) = w.send(&text)?;
    assert_eq!(
        (status, body.as_str()),
        (404, ""),
        "and a new send is not granted"
    );
    Ok(())
}

/// `on` is refused outside a direct conversation (a group and a conversation of unspecified kind), and so is the list; `off` is not.
#[test]
fn a_group_conversation_refuses_on() -> Result<()> {
    let w = World::new(false)?;
    let hw = audit_high_water()?;
    let group = unique("cn-group");
    let reply = w.say_kind(&group, "/notices on echo", Some("group"))?;
    assert!(
        reply.contains(REFUSED_NOT_DIRECT),
        "a group is refused: {reply:?}"
    );
    let reply = w.say_kind(&unique("cn-plain"), "/notices on echo", None)?;
    assert!(
        reply.contains(REFUSED_NOT_DIRECT),
        "a conversation of unspecified kind is refused too: {reply:?}"
    );
    let reply = w.say_kind(&group, "/notices", Some("group"))?;
    assert!(
        reply.contains(REFUSED_LIST_NOT_DIRECT),
        "the list is for a direct conversation: {reply:?}"
    );
    assert_eq!(w.grants("true")?, 0, "no grant was written");
    assert_eq!(w.send("never")?.0, 404, "and a send is not granted");
    assert_eq!(
        notice_audit_rows(hw)?,
        0,
        "refusals and the empty 404 write no notice audit row"
    );

    // positive control: the same text in a direct conversation works, and `off` is allowed from a group
    assert_on_new(&w.direct(&unique("cn-conv"), "/notices on echo")?);
    assert_eq!(w.grants("true")?, 1);
    let reply = w.say_kind(&group, "/notices off echo", Some("group"))?;
    assert_eq!(reply, OFF_ECHO, "off works from a group");
    assert_eq!(w.grants("true")?, 0);
    Ok(())
}

/// A user whose grants do not include `capability:echo` gets the one refusal of an unknown name, which cannot be told from a name that is
/// not a capability.
#[test]
fn a_user_without_the_capability_role_cannot_grant() -> Result<()> {
    let w = World::with_grants(false, &[])?;
    let hw = audit_high_water()?;
    let conv = unique("cn-conv");
    let reply = w.direct(&conv, "/notices on echo")?;
    assert!(
        reply.contains(REFUSED_NAME),
        "no role: the name refusal: {reply:?}"
    );
    let other = w.direct(&conv, "/notices on no_such_capability")?;
    assert!(
        other.contains(REFUSED_NAME),
        "an unknown capability reads the same: {other:?}"
    );
    assert_eq!(w.grants("true")?, 0);
    assert_eq!(w.send("never")?.0, 404);
    assert_eq!(
        notice_audit_rows(hw)?,
        0,
        "refusals and the empty 404 write no notice audit row"
    );
    Ok(())
}

/// The role is re-checked at every send: a grant made while the user held `capability:echo` stops working once the binding is removed
/// through the admin API, and the notices already delivered are not repeated.
#[test]
fn losing_the_role_after_granting_stops_sends() -> Result<()> {
    let w = World::new(false)?;
    assert_on_new(&w.direct(&unique("cn-conv"), "/notices on echo")?);
    let first = unique("cn-first");
    let (status, _retry, body) = w.send(&first)?;
    assert_eq!((status, body.as_str()), (202, r#"{"status":"queued"}"#));
    wait_for_notice(w.adapter()?, &format!("echo: {first}"), 1)?;

    let role = psql_scalar(&format!(
        "SELECT r.name FROM role r JOIN role_permission p ON p.role_id = r.id JOIN role_binding b ON b.role_id = r.id \
         WHERE p.resource = 'capability:echo' AND b.subject_kind = 'user' AND b.subject_id = '{}'",
        w.principal
    ))?;
    ensure!(
        role.starts_with("e2e-fixture-capability:echo-"),
        "the fixture's echo role: {role:?}"
    );
    w.admin_ok(&[
        "binding",
        "delete",
        "--role",
        &role,
        "--subject-kind",
        "user",
        "--subject",
        A_USER,
    ])?;

    let second = unique("cn-second");
    let (status, _retry, body) = w.send(&second)?;
    assert_eq!(
        (status, body.as_str()),
        (404, ""),
        "without the role the send is not granted"
    );
    settle();
    assert_eq!(count_of(w.adapter()?, &format!("echo: {second}"))?, 0);
    assert_eq!(
        count_of(w.adapter()?, &format!("echo: {first}"))?,
        1,
        "the first notice was not repeated"
    );
    Ok(())
}

/// The hourly budget is 20 per user and capability, shared with hook notices: the 21st send is a 429 with a `Retry-After` of whole seconds
/// and one `notice_rate_limited` audit row; 20 are delivered.
#[test]
fn the_21st_send_is_rate_limited() -> Result<()> {
    let w = World::new(false)?;
    assert_on_new(&w.direct(&unique("cn-conv"), "/notices on echo")?);
    let hw = audit_high_water()?;
    let text = unique("cn-burst");
    for n in 1..=20 {
        let (status, _retry, body) = w.send(&text)?;
        assert_eq!(
            (status, body.as_str()),
            (202, r#"{"status":"queued"}"#),
            "send {n}"
        );
    }
    let (status, retry_after, body) = w.send(&text)?;
    assert_eq!(status, 429, "the 21st: {body}");
    assert!(
        body.contains(
            "rate_limited: at most 20 notices per user per capability per hour; see retry-after"
        ),
        "{body}"
    );
    let secs: u32 = retry_after
        .as_deref()
        .unwrap_or_default()
        .parse()
        .with_context(|| format!("Retry-After {retry_after:?}"))?;
    assert!(
        (1..=3600).contains(&secs),
        "Retry-After is whole seconds in 1..=3600: {secs}"
    );

    let wire = format!("echo: {text}");
    wait_for_notice(w.adapter()?, &wire, 20)?;
    settle();
    assert_eq!(
        count_of(w.adapter()?, &wire)?,
        20,
        "the 21st was never queued"
    );
    assert_eq!(
        audit_count(hw, "notice:echo", "notice_queued", "allow")?,
        20
    );
    assert_eq!(
        audit_count(hw, "notice:echo", "notice_rate_limited", "deny")?,
        1
    );
    Ok(())
}

/// A grant has one destination: `on` from a second conversation replaces the first, the list names which is which, and the next notice goes
/// to the new one.
#[test]
fn a_second_conversation_moves_the_destination() -> Result<()> {
    let w = World::new(false)?;
    let (first, second) = (unique("cn-conv-1"), unique("cn-conv-2"));
    assert_on_new(&w.direct(&first, "/notices on echo")?);
    assert_on_moved(&w.direct(&second, "/notices on echo")?);
    assert_eq!(w.grants("capability = 'echo'")?, 1, "still one row");
    assert_eq!(
        psql_scalar(&format!(
            "SELECT conversation_ref FROM notice_grant WHERE principal = '{}'",
            w.principal
        ))?,
        second,
        "the grant points at the second conversation"
    );
    assert!(
        w.direct(&second, "/notices")?.contains("echo: until "),
        "the list names the grant"
    );
    assert!(
        w.direct(&second, "/notices")?.contains(", sent here"),
        "and says it is sent here"
    );
    assert!(
        w.direct(&first, "/notices")?
            .contains(", sent to another conversation"),
        "and from the first conversation, elsewhere"
    );

    let text = unique("cn-moved");
    let (status, _retry, body) = w.send(&text)?;
    assert_eq!((status, body.as_str()), (202, r#"{"status":"queued"}"#));
    assert_eq!(
        psql_scalar(&format!(
            "SELECT conversation_ref FROM hook_notice WHERE principal = '{}' AND hook = 'direct'",
            w.principal
        ))?,
        second,
        "the queued row is addressed to the new destination"
    );
    wait_for_notice(w.adapter()?, &format!("echo: {text}"), 1)?;
    assert_on_renewed(&w.direct(&second, "/notices on echo")?);
    Ok(())
}

/// Deleting the destination conversation removes the grant that points at it; erasing the user removes every grant of the user.
#[test]
fn user_erase_and_conversation_delete_remove_grants() -> Result<()> {
    let w = World::new(false)?;
    let conv = unique("cn-conv-del");
    assert_on_new(&w.direct(&conv, "/notices on echo")?);
    assert_eq!(w.grants("true")?, 1, "precondition: the grant exists");
    let id = w.conversation_id(&conv)?;
    w.admin_ok(&["conversation", "rm", &id])?;
    assert_eq!(
        w.grants("true")?,
        0,
        "the conversation delete removed the grant that pointed at it"
    );

    assert_on_new(&w.direct(&unique("cn-conv-erase"), "/notices on echo")?);
    assert_eq!(w.grants("true")?, 1, "precondition: a new grant exists");
    w.admin_ok(&["user", "disable", A_USER])?;
    w.admin_ok(&["user", "erase", A_USER])?;
    assert_eq!(
        w.grants("true")?,
        0,
        "the user erase removed the user's grants"
    );
    assert_eq!(
        psql_scalar(&format!(
            "SELECT count(*) FROM notice_grant WHERE principal = '{}'",
            w.principal
        ))?,
        "0",
        "no row of the erased user remains"
    );
    Ok(())
}

/// Deleting the capability removes every grant for it, and a registration of the same name afterwards starts empty: the first `on` is a
/// new grant again, and a send before it is not granted.
#[test]
fn capability_delete_removes_grants_and_a_new_registration_starts_empty() -> Result<()> {
    let w = World::new(false)?;
    assert_on_new(&w.direct(&unique("cn-conv"), "/notices on echo")?);
    assert_eq!(
        w.grants("capability = 'echo'")?,
        1,
        "precondition: the grant exists"
    );

    w.admin_ok(&["registry", "delete", "capability", "--name", "echo"])?;
    assert_eq!(
        w.grants("true")?,
        0,
        "the capability delete removed its grants"
    );

    // The same name registered again through the admin API, declaring notices.
    let file =
        std::env::temp_dir().join(format!("kubeclaw-e2e-cn-manifest-{}", std::process::id()));
    let manifest = json!({"name": "echo", "image": format!("ghcr.io/kubeclaw/echo@sha256:{DIGEST}"), "endpoint": ECHO_ENDPOINT,
                          "credentials": [], "hooks": [], "uses": {"notices": true}});
    std::fs::write(&file, manifest.to_string()).context("writing the manifest")?;
    let put = w.admin_ok(&[
        "registry",
        "put",
        "capability",
        "--file",
        file.to_str().unwrap(),
    ]);
    let _ = std::fs::remove_file(&file);
    put?;

    assert_eq!(
        w.grants("true")?,
        0,
        "the new registration starts with no grants"
    );
    // The delete retired echo's service principal, so the old token is refused outright (403), and nothing is queued or delivered.
    let (status, _retry, _body) = w.send("never-after-delete")?;
    assert_eq!(status, 403, "the old service token is refused");
    assert_eq!(w.notice_rows("true")?, 0, "nothing was queued");
    settle();
    assert_eq!(count_of(w.adapter()?, "echo: never-after-delete")?, 0);
    assert_on_new(&w.direct(&unique("cn-conv-again"), "/notices on echo")?);
    assert_eq!(w.grants("capability = 'echo'")?, 1);
    Ok(())
}

/// The user's session lists the grant with the adapter's instance and conversation and the five keys, and `DELETE
/// /v1/notice-grants/echo` stops sends exactly like chat `off`: the next send is the empty 404, a notice queued while the adapter was
/// stopped is not delivered on reconnect, the audit row says `api`, and a second delete is a 204 that audits nothing.
#[test]
fn api_revoke_stops_sends() -> Result<()> {
    let mut w = World::new(false)?;
    let hw = audit_high_water()?;
    let conv = unique("cn-conv");
    assert_on_new(&w.direct(&conv, "/notices on echo")?);
    let token = w.user_session(A_USER, A_USER_PASSWORD)?;
    let base = w.admin.addr.clone();

    let items = list_grants(&base, &token)?;
    assert_eq!(items.len(), 1, "one active grant: {items:?}");
    let mut keys: Vec<&str> = items[0]
        .as_object()
        .ok_or_else(|| anyhow!("item is not an object: {}", items[0]))?
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "capability",
            "channel_instance",
            "conversation_ref",
            "created_at",
            "expires_at"
        ]
    );
    assert_eq!(items[0]["capability"], "echo");
    assert_eq!(items[0]["channel_instance"], A);
    assert_eq!(items[0]["conversation_ref"], conv.as_str());

    let first = unique("cn-first");
    let (status, _retry, body) = w.send(&first)?;
    assert_eq!(
        (status, body.as_str()),
        (202, r#"{"status":"queued"}"#),
        "a granted send is queued"
    );
    wait_for_notice(w.adapter()?, &format!("echo: {first}"), 1)?;

    w.stop_adapter();
    let queued = unique("cn-queued");
    let (status, _retry, _body) = w.send(&queued)?;
    assert_eq!(status, 202, "queued while the adapter is down");
    assert_eq!(w.notice_rows("sent_at IS NULL AND hook = 'direct'")?, 1);

    delete_grants(&base, &token, "/v1/notice-grants/echo")?;
    assert_eq!(w.grants("true")?, 0, "the grant is gone");
    assert!(
        list_grants(&base, &token)?.is_empty(),
        "and no longer listed"
    );
    assert_eq!(
        audit_count(hw, "notice-grant:echo", "notice_revoked", "allow")?,
        1
    );
    assert_eq!(
        psql_scalar(&format!(
            "SELECT via FROM authz_audit WHERE id > {hw} AND resource = 'notice-grant:echo' AND reason = 'notice_revoked'"
        ))?,
        "api"
    );

    let (status, _retry, body) = w.send(&queued)?;
    assert_eq!(
        (status, body.as_str()),
        (404, ""),
        "the next send is not granted"
    );

    // The delete leaves the queued row to the worker, which drops it the next time it handles the instance (it needs a live session).
    w.restart_adapter()?;
    let wire = format!("echo: {queued}");
    wait_until(
        "the worker drops the queued direct row",
        Duration::from_secs(120),
        ticks::TICK_POLL,
        || Ok((w.notice_rows("sent_at IS NULL")? == 0).then_some(())),
        || format!("rows left: {:?}", w.notice_rows("sent_at IS NULL")),
    )?;
    settle();
    assert_eq!(
        count_of(w.adapter()?, &wire)?,
        0,
        "nothing arrives on reconnect"
    );

    let before = audit_count(hw, "notice-grant:echo", "notice_revoked", "allow")?;
    delete_grants(&base, &token, "/v1/notice-grants/echo")?;
    assert_eq!(
        audit_count(hw, "notice-grant:echo", "notice_revoked", "allow")?,
        before,
        "a second delete writes no audit row"
    );
    Ok(())
}

/// Another user's session lists nothing, its delete is a 204 that touches nothing, and the first user's grant still lists and still
/// sends.
#[test]
fn another_users_session_cannot_see_or_revoke_the_grant() -> Result<()> {
    let w = World::new(false)?;
    let hw = audit_high_water()?;
    let conv = unique("cn-conv");
    assert_on_new(&w.direct(&conv, "/notices on echo")?);
    let token_a = w.user_session(A_USER, A_USER_PASSWORD)?;
    let token_b = w.second_user_session()?;
    let base = w.admin.addr.clone();

    assert!(
        list_grants(&base, &token_b)?.is_empty(),
        "the second user sees no grant"
    );
    delete_grants(&base, &token_b, "/v1/notice-grants/echo")?;
    delete_grants(&base, &token_b, "/v1/notice-grants")?;

    assert_eq!(
        w.grants("capability = 'echo'")?,
        1,
        "the grant is still stored"
    );
    let items = list_grants(&base, &token_a)?;
    assert_eq!(items.len(), 1, "and still listed for its owner: {items:?}");
    assert_eq!(items[0]["capability"], "echo");
    assert_eq!(
        audit_count(hw, "notice-grant:echo", "notice_revoked", "allow")?,
        0,
        "the other user's deletes audit nothing"
    );

    let text = unique("cn-still");
    let (status, _retry, body) = w.send(&text)?;
    assert_eq!(
        (status, body.as_str()),
        (202, r#"{"status":"queued"}"#),
        "the owner's send is still queued"
    );
    wait_for_notice(w.adapter()?, &format!("echo: {text}"), 1)?;
    Ok(())
}

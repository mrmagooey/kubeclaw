// e2e/tests/irc.rs
//
// Proves the IRC channel (docs/specs/2026-09-26-v2-irc-channel.md, I1-I17)
// against a REAL Ergo server (e2e/manifests/channel-irc.yaml's own
// ergo-ext container, cluster-up.sh) through the M2e local-credential
// tunnel: the adapter holds its own SASL credential, reaches Ergo through
// the broker's CONNECT tunnel with a TYP_TUNNEL token, and the broker sees
// only opaque TLS.
//
// Scope note (controller ruling, binding over the task-7 brief this file
// was originally drafted from): the adapter is a reference vehicle, not a
// product. There is no in-channel suppression of a turn error and no
// `irc_suppressed_turn_error` log line -- I6 (as amended 2026-09-26) posts
// every turn error, including the not-permitted refusal, back to wherever
// the triggering message came from, exactly the same as a normal reply.
// The "negative" case this file proves is therefore not adapter-side
// suppression at all: it is the coordinator's own quota fail-closed rule
// for the anonymous principal (crates/coordinator/src/quota.rs's
// `check_and_consume`, `QuotaDecision::AnonymousDenied`) -- an unlinked
// IRC account resolves to `ANONYMOUS_PRINCIPAL` (verification: none, no
// matching `identity` row), and with no quota_bucket row provisioned for
// it (neither principal-scoped nor channel-scoped), that principal is
// refused outright rather than treated as unrestricted. The adapter's own
// `reply_lines` (I6) then posts the coordinator's fixed `IRC_ERROR_TEXT`
// back to the channel with no special-casing at all -- one send path,
// same as a normal reply.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` with the
// `kubeclaw-channel-irc:e2e` image in minikube's docker daemon, ergo-ext
// running (192.168.58.12:6697, TLS, cluster-up.sh's own cert generation
// under HARNESS_ERGO_TLS_DIR, default ~/.local/state/kubeclaw-e2e/ergo-tls;
// formerly e2e/.ergo-tls), and the broker catalog's `irc-ergo` Tunnel entry
// plus its /32 egress rule applied (broker.yaml/networkpolicy.yaml).
// e2e/manifests/channel-irc.yaml is NOT applied by cluster-up.sh -- this
// test applies it itself, after its four Secrets exist. Must run with
// `--test-threads=1` (shared namespace, same as every other file in this
// crate).
mod support;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use kubeclaw_channel_irc::{parse_line, serialize_line, wrap_tls, IrcLine, RegState, Registration};

use support::*;

const ERGO_ADDR: &str = "192.168.58.12:6697";
/// TLS verification name -- matches the e2e cert's SAN (cluster-up.sh) and
/// the manifest's own `KUBECLAW_IRC_SERVER_NAME`.
const ERGO_SERVER_NAME: &str = "192.168.58.12";
const CHANNEL_TYPE: &str = "irc";
/// Fixed, matching `e2e/manifests/channel-irc.yaml`'s own
/// `KUBECLAW_CHANNEL_INSTANCE_ID` verbatim -- that env var is hardcoded in
/// the manifest (task-6 report), so there is no `kubectl set env` patch
/// needed here, unlike channel-matrix's bot mxid.
const CHANNEL_INSTANCE: &str = "irc-e2e";
/// Fixed, matching the manifest's `KUBECLAW_IRC_CHANNELS`.
const IRC_CHANNEL: &str = "#kubeclaw";
/// Fixed, matching the manifest's `KUBECLAW_IRC_NICK`/`KUBECLAW_IRC_ACCOUNT`
/// (both hardcoded to "kubeclaw" -- task-6 report).
const BOT_NICK: &str = "kubeclaw";
const ALICE_ACCOUNT: &str = "alice";
const BOB_ACCOUNT: &str = "bob";
/// Fixed, not random, deliberately deviating from the task-7 brief's own
/// wording: this suite's own iteration loop (`cargo test --test irc`) runs
/// repeatedly against the SAME live Ergo instance, whose registered
/// accounts persist across invocations (unlike a fresh `cluster-up.sh`
/// run) -- a random password each run would make every run after the
/// first unable to re-register (NickServ refuses re-registering an
/// existing account) while also being unable to know the PRIOR run's
/// password to log in with instead. `ensure_ergo_account` below treats
/// "already registered" the same as a fresh success for exactly this
/// reason; a stable password is what makes that safe.
const BOT_PASSWORD: &str = "kubeclaw-e2e-bot-pw";
const ALICE_PASSWORD: &str = "alice-e2e-pw";
const BOB_PASSWORD: &str = "bob-e2e-pw";
/// The local KubeClaw account alice's IRC identity is linked to.
const LOCAL_USERNAME: &str = "e2e-irc-alice";
const ADMIN_USERNAME: &str = "e2e-irc-admin";
const ADMIN_PASSWORD: &str = "irc-correct-horse-battery";
/// Sha256 of the empty string -- same well-formed-but-meaningless digest
/// convention `tunnel.rs`/`registry_authz_dod.rs` already use for a channel
/// manifest's `image`, which nothing in this suite ever pulls or runs.
const FAKE_DIGEST: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
/// `crates/store/src/lib.rs::ANONYMOUS_PRINCIPAL` -- duplicated as a
/// literal, not imported, for the same reason `matrix.rs`'s own copy of
/// this constant documents: this crate depends on `kubeclaw-broker` and
/// (now) `kubeclaw-channel-irc`, but not `kubeclaw-store`.
const ANONYMOUS_PRINCIPAL: &str = "00000000-0000-0000-0000-000000000001";
/// Duplicated from `reference/channel-irc/src/lib.rs`'s own (private)
/// `IRC_ERROR_TEXT` -- the fixed, detail-free text the adapter posts in
/// place of a turn's real reply whenever its `OutboundEnd` carries an
/// error (I6). Not exported by that crate (deliberately private, an
/// adapter-internal constant), so this is the same "one literal, not a
/// shared type" tradeoff `matrix.rs`'s own doc comments make elsewhere in
/// this crate.
const IRC_ERROR_TEXT: &str = "Sorry, something went wrong processing that message.";

/// The CA ergo-ext serves: `ca.pem` in harness-lib.sh's HARNESS_ERGO_TLS_DIR (`support::ergo_tls_dir`, outside every
/// checkout), never this checkout's own e2e/.ergo-tls, which another worktree's cluster-up.sh never wrote.
fn ca_file_path() -> PathBuf {
    ergo_tls_dir().join("ca.pem")
}

fn manifest_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests/channel-irc.yaml")
}

fn cmd(command: &str, params: &[&str]) -> IrcLine {
    IrcLine {
        command: command.to_string(),
        params: params.iter().map(|s| s.to_string()).collect(),
        ..Default::default()
    }
}

// ---------- a small, bounded-read IRC client dialing ergo-ext DIRECTLY
// (host -> 192.168.58.12:6697, never through the broker tunnel -- only
// the adapter under test goes through that) ----------

/// A host-side IRC client wrapping `reference/channel-irc`'s own
/// `wrap_tls` (real rustls, the CA at `ergo_tls_dir()/ca.pem`, certificate
/// verification never skipped) around a plain `tokio::net::TcpStream`.
/// Every read is bounded by `tokio::time::timeout` -- `read_line_raw`
/// never calls an unbounded `AsyncBufReadExt::read_line` directly; a
/// timeout there is a normal "nothing yet" outcome for the caller to
/// re-check its own overall deadline against, not a hard error.
struct TestConn {
    stream: BufReader<tokio_rustls::client::TlsStream<tokio::net::TcpStream>>,
}

impl TestConn {
    async fn connect(ca_file: &str) -> Result<Self> {
        let tcp = tokio::net::TcpStream::connect(ERGO_ADDR)
            .await
            .with_context(|| format!("connecting to ergo-ext at {ERGO_ADDR}"))?;
        let tls = wrap_tls(tcp, ERGO_SERVER_NAME, Some(ca_file))
            .await
            .context("TLS handshake with ergo-ext (CA-verified, never skipped)")?;
        Ok(TestConn {
            stream: BufReader::new(tls),
        })
    }

    async fn send_line(&mut self, line: &IrcLine) -> Result<()> {
        let wire = serialize_line(line).map_err(|e| {
            anyhow::anyhow!("refusing to send a malformed IRC line {line:?}: {e:?}")
        })?;
        self.stream
            .write_all(wire.as_bytes())
            .await
            .context("writing to ergo-ext")
    }

    /// One bounded read attempt. `Ok(None)` means the per-call bound
    /// elapsed with no complete line yet -- an ordinary outcome the caller
    /// loops on against its own overall deadline, never confused with a
    /// real I/O error or a closed connection.
    async fn read_line_raw(&mut self, per_read: Duration) -> Result<Option<String>> {
        let mut raw = String::new();
        match tokio::time::timeout(per_read, self.stream.read_line(&mut raw)).await {
            Ok(Ok(0)) => bail!("ergo-ext closed the connection"),
            Ok(Ok(_)) => Ok(Some(raw)),
            Ok(Err(e)) => Err(e).context("reading from ergo-ext"),
            Err(_) => Ok(None), // per-read bound elapsed; not a failure
        }
    }

    /// Reads lines, transparently answering `PING` (this client's own
    /// connection loop's job, exactly as `Registration`'s own doc comment
    /// describes for the adapter), until `pred` matches one -- bounded
    /// overall by `budget`, with every individual read itself bounded via
    /// `read_line_raw`.
    async fn read_until(
        &mut self,
        budget: Duration,
        mut pred: impl FnMut(&IrcLine) -> bool,
    ) -> Result<IrcLine> {
        let deadline = Instant::now() + budget;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                bail!("timed out after {budget:?} waiting for a matching IRC line from ergo-ext");
            }
            let per_read = remaining.min(Duration::from_secs(5));
            let Some(raw) = self.read_line_raw(per_read).await? else {
                continue;
            };
            let Some(parsed) = parse_line(&raw) else {
                continue;
            };
            if parsed.command == "PING" {
                let token = parsed.params.first().map(String::as_str).unwrap_or("");
                self.send_line(&cmd("PONG", &[token])).await?;
                continue;
            }
            if pred(&parsed) {
                return Ok(parsed);
            }
        }
    }
}

/// Registers `nick`'s Ergo account via NickServ `REGISTER` (I12) over a
/// short-lived plain connection (no CAP/SASL -- the account doesn't exist
/// yet). Idempotent across repeated runs of this suite against the SAME
/// live Ergo (see `BOT_PASSWORD`'s own doc comment): a NOTICE saying the
/// account is already registered counts as success, same as a fresh
/// "Account created"/"now logged in" confirmation. Anything else, or a
/// timeout, is a hard failure.
///
/// Not used directly for setup (see `ensure_ergo_account` below): a nick
/// belonging to an ALREADY-registered account is reserved by Ergo, and an
/// anonymous `NICK`/`USER` claiming it never even reaches `001` (observed
/// live -- the connection sits unregistered, nick still `*`, until Ergo
/// itself disconnects it) -- so this function alone is only correct the
/// very first time an account is created, before anything has reserved
/// its nick.
async fn register_ergo_account(ca_file: &str, nick: &str, password: &str) -> Result<()> {
    let mut conn = TestConn::connect(ca_file).await?;
    conn.send_line(&cmd("NICK", &[nick])).await?;
    conn.send_line(&cmd("USER", &[nick, "0", "*", nick]))
        .await?;
    conn.read_until(Duration::from_secs(15), |l| l.command == "001")
        .await
        .with_context(|| format!("{nick} never received RPL_WELCOME (001) from ergo-ext"))?;
    conn.send_line(&cmd(
        "PRIVMSG",
        &[
            "NickServ",
            &format!("REGISTER {password} {nick}@example.invalid"),
        ],
    ))
    .await?;
    conn.read_until(Duration::from_secs(15), |l| {
        l.command == "NOTICE"
            && l.params.last().is_some_and(|t| {
                let t = t.to_lowercase();
                t.contains("now logged in")
                    || t.contains("already registered")
                    || t.contains("already exists")
            })
    })
    .await
    .with_context(|| format!("{nick} never got a NickServ registration confirmation"))?;
    Ok(())
}

/// Idempotent across repeated runs of this suite against the SAME live
/// Ergo instance (see `BOT_PASSWORD`'s own doc comment): first PROBES
/// whether `nick`'s account already exists and this exact fixed password
/// still logs into it, via a real SASL login (the same `Registration`
/// state machine `sasl_login_and_join` drives for alice/bob's own
/// assertion-phase connections, just with no channel to join). If that
/// succeeds, the account is already set up correctly and there is nothing
/// left to do. Only if it fails does this fall through to
/// `register_ergo_account`'s fresh, plain `NICK`/`USER` + NickServ
/// `REGISTER` flow -- safe to attempt in that case because a nick with no
/// registered account behind it (the reason a real "doesn't exist yet"
/// SASL attempt fails) is never nick-reserved, unlike an existing
/// account's own nick (see `register_ergo_account`'s own doc comment for
/// why that path alone is not idempotent).
async fn ensure_ergo_account(ca_file: &str, nick: &str, password: &str) -> Result<()> {
    let mut probe = TestConn::connect(ca_file).await?;
    let sasl_probe = sasl_login_and_join(
        &mut probe,
        Registration::new(
            nick.to_string(),
            nick.to_string(),
            password.to_string(),
            vec![],
        ),
        Duration::from_secs(30), // the real logins' budget: a slow Ergo must not fall through to REGISTER
    )
    .await;
    drop(probe);
    if sasl_probe.is_ok() {
        return Ok(());
    }
    register_ergo_account(ca_file, nick, password).await
}

/// Drives `reg` to completion over `conn` -- CAP LS/REQ, `AUTHENTICATE
/// PLAIN`, `CAP END`, then `JOIN` every configured channel -- exactly the
/// same wire sequence `Registration`'s own doc comment documents for the
/// adapter itself. Answers `PING` inline, same reasoning as
/// `TestConn::read_until`.
async fn sasl_login_and_join(
    conn: &mut TestConn,
    mut reg: Registration,
    budget: Duration,
) -> Result<()> {
    for l in reg.on_line(None) {
        conn.send_line(&l).await?;
    }
    let deadline = Instant::now() + budget;
    loop {
        match reg.state() {
            RegState::Ready => return Ok(()),
            RegState::Failed(reason) => bail!("IRC SASL registration failed: {reason}"),
            _ => {}
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            bail!(
                "timed out after {budget:?} driving IRC SASL registration, stuck in state {:?}",
                reg.state()
            );
        }
        let per_read = remaining.min(Duration::from_secs(5));
        let Some(raw) = conn.read_line_raw(per_read).await? else {
            continue;
        };
        let Some(parsed) = parse_line(&raw) else {
            continue;
        };
        if parsed.command == "PING" {
            let token = parsed.params.first().map(String::as_str).unwrap_or("");
            conn.send_line(&cmd("PONG", &[token])).await?;
            continue;
        }
        for l in reg.on_line(Some(&parsed)) {
            conn.send_line(&l).await?;
        }
    }
}

/// Bounded wait for `bot_nick` to appear in `channel`'s live `NAMES` list,
/// re-polling every 500ms until `budget` elapses. Exists so the assertions
/// below never race the adapter's own IRC connect+JOIN (the Deployment has
/// no readiness probe -- `kubectl rollout status` only proves the
/// container started, not that its IRC registration handshake with Ergo
/// has completed) -- a message sent to a channel the bot hasn't joined yet
/// would simply never reach it, which is a harness race, not a product
/// failure, and this is what turns that race into a bounded wait on a real
/// positive event instead.
async fn wait_for_bot_in_channel(
    conn: &mut TestConn,
    channel: &str,
    bot_nick: &str,
    budget: Duration,
) -> Result<()> {
    let deadline = Instant::now() + budget;
    loop {
        conn.send_line(&cmd("NAMES", &[channel])).await?;
        let mut found = false;
        conn.read_until(Duration::from_secs(10), |l| {
            if l.command == "353" {
                if let Some(names) = l.params.last() {
                    if names
                        .split_whitespace()
                        .any(|n| n.trim_start_matches(['@', '+', '%']) == bot_nick)
                    {
                        found = true;
                    }
                }
            }
            l.command == "366"
        })
        .await
        .context("NAMES never got a RPL_ENDOFNAMES (366) reply")?;
        if found {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!("bot {bot_nick:?} never appeared in {channel}'s NAMES list within {budget:?}");
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

// ---------- coordinator admin-surface plumbing (mirrors tunnel.rs's own
// admin_session()/write_json_file(), which predates the shared
// mint_channel_token_via_cli helper and drives several PUT/DELETE calls
// against ONE session, the shape this file also needs: registry put
// channel, channel-instance put, channel-token mint, user create,
// link-identity, all as the same operator) ----------

struct AdminSession {
    _coordinator_pf: PortForward,
    _pg_pf: PortForward,
    admin_addr: String,
    admin_binary: PathBuf,
    token: String,
}

fn admin_session() -> Result<AdminSession> {
    let coordinator_pf = PortForward::start("coordinator", 9002)?;
    let admin_addr = format!("http://127.0.0.1:{}", coordinator_pf.local_port);
    let admin_binary = admin_cli_binary()?;

    let pg_pf = PortForward::start("postgres", 5432)?;
    let database_url = format!(
        "postgres://kubeclaw:kubeclaw-e2e-password@127.0.0.1:{}/kubeclaw",
        pg_pf.local_port
    );
    seed_local_admin_if_missing(&database_url, ADMIN_USERNAME, ADMIN_PASSWORD)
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
        _coordinator_pf: coordinator_pf,
        _pg_pf: pg_pf,
        admin_addr,
        admin_binary,
        token,
    })
}

fn write_json_file(name: &str, body: &serde_json::Value) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "kubeclaw-e2e-irc-{name}-{}.json",
        std::process::id()
    ));
    std::fs::write(&path, serde_json::to_vec(body).expect("serialise")).expect("write json file");
    path
}

/// Registers `irc` via the real production write path (controller ruling
/// 1): `credential_mode: local`, `verification: none`, `allowed_entries:
/// ["irc-ergo"]`, every `features` field populated. `registry put` is an
/// upsert, so this needs no defensive pre-delete, unlike
/// `put_channel_instance` below.
fn register_irc_channel_type(admin: &AdminSession) -> Result<()> {
    let file = write_json_file(
        "channel-type",
        &serde_json::json!({
            "type": CHANNEL_TYPE,
            "image": format!("registry.example/kubeclaw-channel-irc@sha256:{FAKE_DIGEST}"),
            "credential_mode": "local",
            "verification": "none",
            "allowed_entries": ["irc-ergo"],
            "features": {"streaming": false, "attachments": false, "threads": false, "reactions": false, "max_message_bytes": 4096}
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

/// `channel-instance put --file ... --credential-out <tmp>` (controller
/// ruling 1): a credential is minted and printed ONLY on create (PUT of a
/// NEW id), never on an updating PUT -- so this defensively deletes any
/// stale `irc-e2e` row first (a prior run's `TestFixtures::drop` normally
/// removes it, but a forcibly-killed prior run might not have), making
/// this call reliably a *create* every time, never a silent no-op PUT that
/// mints nothing.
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
        &serde_json::json!({"id": CHANNEL_INSTANCE, "type": CHANNEL_TYPE, "config": {}}),
    );
    let out_path = std::env::temp_dir().join(format!(
        "kubeclaw-e2e-irc-credential-{}",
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

/// `channel-token mint --channel-type irc --entry irc-ergo` (controller
/// ruling 1) -- the tunnel token the adapter's own CONNECT handshake
/// presents to the broker, naming the `irc-ergo` catalog entry
/// `allowed_entries` above authorizes.
fn mint_tunnel_token(admin: &AdminSession) -> Result<String> {
    let out_path = std::env::temp_dir().join(format!(
        "kubeclaw-e2e-irc-tunnel-token-{}",
        std::process::id()
    ));
    let result = run_admin_cli(
        &admin.admin_binary,
        &admin.admin_addr,
        &[
            "channel-token",
            "mint",
            "--channel-type",
            CHANNEL_TYPE,
            "--entry",
            "irc-ergo",
            "--workload",
            CHANNEL_INSTANCE,
            "--principal",
            CHANNEL_INSTANCE,
            "--token",
            &admin.token,
            "--credential-out",
            out_path.to_str().unwrap(),
        ],
        None,
    );
    let (ok, _out, stderr) = result?;
    if !ok {
        let _ = std::fs::remove_file(&out_path);
        bail!("minting the irc tunnel token failed: {stderr}");
    }
    let token = std::fs::read_to_string(&out_path)
        .context("reading the minted tunnel token from --credential-out")?;
    let _ = std::fs::remove_file(&out_path);
    Ok(token.trim().to_string())
}

/// Creates the local KubeClaw account alice's IRC identity links to.
/// Idempotent (delete-then-create): same reasoning as
/// `put_channel_instance`'s own doc comment.
fn create_local_user(admin: &AdminSession) -> Result<()> {
    // A fresh row is needed: `user create` below is not idempotent (not an admin seed).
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

/// `link-identity` (controller ruling 1, step 7): provider
/// `channel:irc-e2e`, subject alice's bare IRC account name `alice`. Create
/// -only server-side, so this defensively unlinks first (best-effort,
/// ignoring the result -- a fresh cluster has nothing to unlink).
fn link_alice_identity(admin: &AdminSession) -> Result<()> {
    let _ = run_admin_cli(
        &admin.admin_binary,
        &admin.admin_addr,
        &[
            "unlink-identity",
            "--provider",
            &format!("channel:{CHANNEL_INSTANCE}"),
            "--subject",
            ALICE_ACCOUNT,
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
            ALICE_ACCOUNT,
            "--username",
            LOCAL_USERNAME,
            "--token",
            &admin.token,
        ],
        None,
    )?;
    if !ok {
        bail!("linking alice's identity failed: {stderr}");
    }
    Ok(())
}

/// RAII guard: tears down every row/Secret/Deployment this suite creates
/// (controller ruling 3), best-effort (`let _ =` throughout, same
/// convention as `tunnel.rs`'s own `ChannelTypeGuard` -- cleanup must never
/// itself panic during unwind and mask a real assertion failure). Created
/// immediately after the admin session so it fires regardless of how far
/// setup got before a later step failed.
struct TestFixtures {
    admin_binary: PathBuf,
    admin_addr: String,
    token: String,
}

impl Drop for TestFixtures {
    fn drop(&mut self) {
        let _ = run_admin_cli(
            &self.admin_binary,
            &self.admin_addr,
            &[
                "unlink-identity",
                "--provider",
                &format!("channel:{CHANNEL_INSTANCE}"),
                "--subject",
                ALICE_ACCOUNT,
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
        // Teardown of the test-created user, not a seed.
        let _ = psql_scalar(&format!(
            r#"DELETE FROM "user" WHERE username = '{LOCAL_USERNAME}'"#
        ));
        let _ = kubectl(&[
            "-n",
            NAMESPACE,
            "delete",
            "deployment",
            "channel-irc",
            "--ignore-not-found",
        ]);
        let _ = kubectl(&[
            "-n",
            NAMESPACE,
            "delete",
            "secret",
            "channel-irc-credentials",
            "channel-irc-tunnel-token",
            "channel-irc-irc-password",
            "channel-irc-ca",
            "--ignore-not-found",
        ]);
    }
}

fn create_secrets(channel_credential: &str, tunnel_token: &str) -> Result<()> {
    let ca_pem = std::fs::read(ca_file_path()).with_context(|| {
        format!(
            "reading {} -- did cluster-up.sh (or cluster-refresh.sh, which recreates a stale ergo-ext) generate it? \
             Set KUBECLAW_E2E_ERGO_TLS_DIR if the fixture profile was brought up with a different one",
            ca_file_path().display()
        )
    })?;
    create_binary_secret_multi(
        "channel-irc-credentials",
        &[("credential", channel_credential.as_bytes())],
    )?;
    create_binary_secret_multi(
        "channel-irc-tunnel-token",
        &[("token", tunnel_token.as_bytes())],
    )?;
    create_binary_secret_multi(
        "channel-irc-irc-password",
        &[("password", BOT_PASSWORD.as_bytes())],
    )?;
    create_binary_secret_multi("channel-irc-ca", &[("ca.pem", ca_pem.as_slice())])?;
    Ok(())
}

fn deploy_channel_irc() -> Result<()> {
    // Whether the Deployment already existed BEFORE this apply matters:
    // on a repeat run reusing an existing Deployment, an immediate
    // `rollout restart` is needed to force a fresh pod onto the just
    // recreated Secrets (otherwise only picked up once kubelet's own
    // periodic Secret-volume sync notices them). On a brand-new Deployment
    // (this suite's first run against a cluster), applying it already
    // starts exactly one pod generation -- an immediate `rollout restart`
    // right on top of that would start a SECOND generation before the
    // first is even ready, and both would independently dial Ergo and SASL
    // -login as the SAME "kubeclaw" account concurrently (observed live:
    // two overlapping `Client connected [kubeclaw]` sessions from two pod
    // IPs, ~1s apart, one of which then wins the account and the other
    // gets disconnected minutes later) -- a self-inflicted race, not a
    // product bug, that this avoids by only restarting when there is an
    // old generation to actually displace.
    let existed_before = kubectl(&["-n", NAMESPACE, "get", "deployment", "channel-irc"]).is_ok();
    kubectl(&[
        "-n",
        NAMESPACE,
        "apply",
        "-f",
        manifest_path().to_str().unwrap(),
    ])?;
    if existed_before {
        restart_deployment_and_wait_stable("channel-irc", "app=channel-irc")
            .context("channel-irc never became ready (and stayed the only generation answering)")
    } else {
        let outcome = wait_for_deployment("channel-irc", Duration::from_secs(90));
        if outcome != RolloutOutcome::Ready {
            bail!("HARNESS_BROKEN: deployment/channel-irc never became Ready");
        }
        Ok(())
    }
}

fn wait_for_tunnel_audit_allowed(entry: &str, budget: Duration) -> Result<()> {
    let deadline = Instant::now() + budget;
    loop {
        if let Ok(logs) = deployment_logs("broker") {
            if logs.lines().any(|l| {
                l.contains("tunnel_audit")
                    && l.contains("event=connect")
                    && l.contains(&format!("entry={entry}"))
                    && l.contains("decision=allowed")
            }) {
                return Ok(());
            }
        }
        if Instant::now() >= deadline {
            bail!("broker never logged a tunnel_audit allowed line for entry={entry} within {budget:?}");
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Best-effort clear of the quota rows the anonymous-fail-closed negative
/// assertion below depends on being ABSENT (`quota::check_and_consume`'s
/// own carve-out: `ANONYMOUS_PRINCIPAL` with neither a principal-scoped nor
/// a channel-scoped bucket is refused outright). This suite never seeds
/// either row itself (unlike `matrix.rs`, which needs them present so its
/// pre-link anonymous turn can succeed) -- this only guards against one a
/// DIFFERENT, earlier-run suite left behind (matrix.rs's own doc comment
/// on `QuotaCleanup` explains the same global-row hazard from the other
/// side).
fn clear_anonymous_quota_rows() {
    let _ = psql_scalar(&format!(
        "DELETE FROM quota_bucket WHERE principal = '{ANONYMOUS_PRINCIPAL}' AND kind = 'llm_turn' \
         AND channel_instance_id IS NULL"
    ));
    let _ = psql_scalar(&format!(
        "DELETE FROM quota_bucket WHERE channel_instance_id = '{CHANNEL_INSTANCE}' AND kind = 'llm_turn' \
         AND principal IS NULL"
    ));
}

#[test]
fn irc_channel_positive_anonymous_denied_and_tunnel_proof() -> Result<()> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("building a tokio runtime for the IRC test client")?;
    rt.block_on(run_irc_e2e())
}

async fn run_irc_e2e() -> Result<()> {
    adopt_or_bring_up().map(|(ring, _)| ring)
        .context("bringing up broker+coordinator with a fresh shared signing key")?;
    let admin = admin_session()?;
    let _fixtures = TestFixtures {
        admin_binary: admin.admin_binary.clone(),
        admin_addr: admin.admin_addr.clone(),
        token: admin.token.clone(),
    };
    clear_anonymous_quota_rows();

    // ---------- setup, through the production paths, in order (controller
    // ruling 1) ----------
    register_irc_channel_type(&admin)?;
    let channel_credential = put_channel_instance(&admin)?;
    let tunnel_token = mint_tunnel_token(&admin)?;

    let ca_path = ca_file_path();
    let ca_path_str = ca_path
        .to_str()
        .context("the ergo-tls ca.pem path is not valid UTF-8")?
        .to_string();

    ensure_ergo_account(&ca_path_str, BOT_NICK, BOT_PASSWORD)
        .await
        .context("registering the bot's own Ergo account via NickServ")?;
    ensure_ergo_account(&ca_path_str, ALICE_ACCOUNT, ALICE_PASSWORD)
        .await
        .context("registering alice's Ergo account via NickServ")?;
    ensure_ergo_account(&ca_path_str, BOB_ACCOUNT, BOB_PASSWORD)
        .await
        .context("registering bob's Ergo account via NickServ")?;

    create_secrets(&channel_credential, &tunnel_token)?;
    deploy_channel_irc()?;

    create_local_user(&admin)?;
    link_alice_identity(&admin)?;

    // ---------- 1. positive: alice (linked) addresses the bot in-channel ----------
    let mut alice = TestConn::connect(&ca_path_str).await?;
    sasl_login_and_join(
        &mut alice,
        Registration::new(
            ALICE_ACCOUNT.to_string(),
            ALICE_ACCOUNT.to_string(),
            ALICE_PASSWORD.to_string(),
            vec![IRC_CHANNEL.to_string()],
        ),
        Duration::from_secs(30),
    )
    .await
    .context("alice's SASL login + JOIN never completed")?;
    wait_for_bot_in_channel(&mut alice, IRC_CHANNEL, BOT_NICK, Duration::from_secs(60))
        .await
        .context("the bot never appeared in #kubeclaw's NAMES list")?;

    alice
        .send_line(&cmd(
            "PRIVMSG",
            &[IRC_CHANNEL, &format!("{BOT_NICK}: hello")],
        ))
        .await?;
    let reply = alice
        .read_until(Duration::from_secs(45), |l| {
            l.command == "PRIVMSG"
                && l.params.first().map(String::as_str) == Some(IRC_CHANNEL)
                && l.prefix
                    .as_deref()
                    .is_some_and(|p| p.starts_with(&format!("{BOT_NICK}!")))
        })
        .await
        .context("no reply arrived in #kubeclaw for alice's addressed message")?;
    assert_eq!(
        reply.params.get(1).map(String::as_str),
        Some("echo: hello"),
        "alice (linked) must get the fake LLM's plain echo reply, unmodified"
    );

    // ---------- 2. tunnel_audit proof ----------
    wait_for_tunnel_audit_allowed("irc-ergo", Duration::from_secs(30))?;

    // ---------- 3. negative: bob (unlinked -> anonymous, no quota bucket) ----------
    let mut bob = TestConn::connect(&ca_path_str).await?;
    sasl_login_and_join(
        &mut bob,
        Registration::new(
            BOB_ACCOUNT.to_string(),
            BOB_ACCOUNT.to_string(),
            BOB_PASSWORD.to_string(),
            vec![IRC_CHANNEL.to_string()],
        ),
        Duration::from_secs(30),
    )
    .await
    .context("bob's SASL login + JOIN never completed")?;

    bob.send_line(&cmd(
        "PRIVMSG",
        &[IRC_CHANNEL, &format!("{BOT_NICK}: hello from bob")],
    ))
    .await?;
    let refusal = bob
        .read_until(Duration::from_secs(45), |l| {
            l.command == "PRIVMSG"
                && l.params.first().map(String::as_str) == Some(IRC_CHANNEL)
                && l.prefix
                    .as_deref()
                    .is_some_and(|p| p.starts_with(&format!("{BOT_NICK}!")))
        })
        .await
        .context(
            "the bot never posted the not-permitted refusal for bob's unlinked in-channel message",
        )?;
    assert_eq!(
        refusal.params.get(1).map(String::as_str),
        Some(IRC_ERROR_TEXT),
        "bob (unlinked -> anonymous, no quota bucket) must get exactly IRC_ERROR_TEXT, not a real reply"
    );

    Ok(())
}

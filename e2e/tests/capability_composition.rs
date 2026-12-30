// e2e/tests/capability_composition.rs
//
// Capability composition (docs/specs/2026-10-02-v2-capability-composition.md §8.3):
// a real capability (reference/capability-summarise, T2, dialled by the real
// coordinator) calls the LLM through the workload gateway -- reached only through
// the broker's `kubeclaw-gateway` passthrough route -- using a real delegation
// token, against the mock LLM (reference/fake-llm). Requires a cluster from
// `cd e2e && ./cluster-up.sh`; run with `--test-threads=1`.
//
// Conventions in this file:
//   * Every count is a before/after DELTA (fake-llm's `/debug/calls`, the
//     `authz_audit` id high-water mark): the suite is re-runnable and other
//     suites share the fake.
//   * The nested call is located by POSITION in the delta (a turn that calls
//     `summarise` is exactly [turn call 1, NESTED, turn call 2], strictly
//     sequential), never as "the last request".
//   * Every "X did not happen" assertion has a positive control in the same test.
//   * A turn-mode delegation is minted ONLY if the callee's live `uses` is non-empty (spec D5).
//     So `uses` EMPTY -> summarise gets no delegation and never calls the gateway ("no
//     delegation token on this call"); `not_declared` needs a NON-EMPTY `uses` without `llm`.
//   * `the_gateway_messages_route_reaches_the_prefixed_provider_path` relies on the e2e overlay's
//     `KUBECLAW_LLM_PROVIDERS` value `anthropic=anthropic:anthropic:/anthropic/v1/messages;...`: fake-llm records `request_path`.
//   * Depth-exceeded is cycle 2 (the gateway's `/mcp`): the depth test mints delegation tokens
//     at chosen depths with the shared signing key.
//   * capability-echo's logs carry ANSI colour codes: callee-dial counts strip them and match
//     the bare principal UUID (`EchoWatch`): before/after deltas only. Each seed recreates the
//     test users with a fresh UUID (DB default `gen_random_uuid()` on `INSERT ... RETURNING id`;
//     only `svc:summarise` persists across reruns), so a seeded user has no earlier log lines; the delta still guards against any other noise.
mod support;

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use base64::Engine;
use kubeclaw_broker::KeyRing;
use serde_json::{json, Value};

use support::*;

const SUMMARISE_ENDPOINT: &str =
    "http://capability-summarise.kubeclaw-e2e.svc.cluster.local:8080/mcp";
/// The coordinator's `DEFAULT_MODEL` (`KUBECLAW_MODEL` is unset in the e2e manifest),
/// which is also the gateway's default allow-list.
const MODEL: &str = "claude-3-5-sonnet-fake";
/// Value of `broker-credentials/anthropic-fake-key` (see e2e/tests/turn.rs).
const FAKE_ANTHROPIC_KEY: &str = "fake-anthropic-key-e2e";
/// Value of `broker-credentials/demo-secret-token`, stamped on `echo-credentialed` (egress.rs).
const ECHO_REAL_SECRET: &str = "upstream-secret-abc123";

fn ring() -> &'static KeyRing {
    static RING: OnceLock<KeyRing> = OnceLock::new();
    RING.get_or_init(|| {
        adopt_or_bring_up().map(|(ring, _)| ring)
            .expect("failed to seed the shared signing key and bring up broker + coordinator")
    })
}

/// Brings the broker + coordinator up FIRST (`ring()` seeds `broker-signing-key`; until then the
/// broker sits in ContainerCreating, capability-summarise cannot fetch `/keys` and fails its
/// startup probe), then waits for capability-summarise. If it is already in CrashLoopBackOff from
/// those failed probes, one `rollout restart` resets the backoff.
fn summarise_ready() -> Result<()> {
    let _ = ring();
    if wait_for_deployment("capability-summarise", Duration::from_secs(120))
        == RolloutOutcome::Ready
    {
        return Ok(());
    }
    kubectl(&[
        "-n",
        NAMESPACE,
        "rollout",
        "restart",
        "deployment/capability-summarise",
    ])
    .context("restarting deployment/capability-summarise")?;
    if wait_for_deployment("capability-summarise", Duration::from_secs(120))
        == RolloutOutcome::Ready
    {
        return Ok(());
    }
    let describe = kubectl(&[
        "-n",
        NAMESPACE,
        "describe",
        "pod",
        "-l",
        "app=capability-summarise",
    ])
    .unwrap_or_else(|e| format!("(describe failed: {e})"));
    let logs = kubectl(&[
        "-n",
        NAMESPACE,
        "logs",
        "deploy/capability-summarise",
        "--tail=40",
    ])
    .unwrap_or_else(|e| format!("(logs failed: {e})"));
    bail!("HARNESS_BROKEN: deployment/capability-summarise never became Ready, even after a restart -- is e2e/manifests/capability-summarise.yaml applied and capability-summarise:e2e built (cluster-up.sh)?\n--- describe ---\n{describe}\n--- logs ---\n{logs}")
}

/// A temp file removed on drop (also on a panicking/early-returning test).
struct TempFile(std::path::PathBuf);

impl std::ops::Deref for TempFile {
    type Target = std::path::Path;
    fn deref(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn write_file(name: &str, contents: &str) -> TempFile {
    let path = std::env::temp_dir().join(format!(
        "kubeclaw-e2e-composition-{name}-{}",
        std::process::id()
    ));
    // The name is pid-scoped, so a leftover is ours (a killed run): remove it, then `create_new`
    // (refuses symlinks and existing files) with an owner-only mode (the channel credential).
    let _ = std::fs::remove_file(&path);
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .and_then(|mut f| f.write_all(contents.as_bytes()))
        .expect("write temp file");
    TempFile(path)
}

fn principal_uuid(username: &str) -> Result<String> {
    let id = psql_scalar(&format!(
        "SELECT id FROM \"user\" WHERE username = '{username}'"
    ))?;
    if id.is_empty() {
        bail!("no user row for {username:?} -- a seed problem, not a test result");
    }
    Ok(id)
}

/// Every upstream call fake-llm has seen (`POST /v1/messages`, `/v1/embeddings` and
/// `/v1/chat/completions`), in
/// arrival order; filter by path with `calls_to`.
fn llm_call_list() -> Result<Vec<Value>> {
    let pf = PortForward::start("fake-llm", 8080)?;
    let v: Value =
        reqwest::blocking::get(format!("http://127.0.0.1:{}/debug/calls", pf.local_port))
            .context("GET /debug/calls")?
            .json()?;
    let calls = v["calls"]
        .as_array()
        .cloned()
        .context("fake-llm /debug/calls has no calls array")?;
    if v["count"].as_u64() != Some(calls.len() as u64) {
        bail!("fake-llm /debug/calls count disagrees with its calls array: {v}");
    }
    Ok(calls)
}

fn llm_calls() -> Result<usize> {
    Ok(llm_call_list()?.len())
}

/// Calls recorded since `before` (a prior `llm_calls()`); a shrunk list (fake-llm restarted)
/// is a diagnosable failure, not an underflow.
fn calls_since(before: usize) -> Result<Vec<Value>> {
    let calls = llm_call_list()?;
    match calls.get(before..) {
        Some(d) => Ok(d.to_vec()),
        None => bail!(
            "HARNESS_BROKEN: fake-llm call list shrank (before={before}, after={}): did fake-llm restart mid-test?",
            calls.len()
        ),
    }
}

/// The recorded calls to one fake-llm path (`/v1/messages`, `/v1/embeddings` or
/// `/v1/chat/completions`).
fn calls_to<'a>(calls: &'a [Value], path: &str) -> Vec<&'a Value> {
    calls
        .iter()
        .filter(|c| c["path"].as_str() == Some(path))
        .collect()
}

/// How many upstream calls happened since `before`.
fn llm_delta(before: usize) -> Result<usize> {
    Ok(calls_since(before)?.len())
}

/// True if any header NAME is `name` (case-insensitive) on a recorded call.
fn has_header(call: &Value, name: &str) -> bool {
    call["headers"]
        .as_object()
        .is_some_and(|h| h.keys().any(|k| k.eq_ignore_ascii_case(name)))
}

/// True if any header VALUE on a recorded call contains `needle`.
fn any_header_value_contains(call: &Value, needle: &str) -> bool {
    call["headers"].as_object().is_some_and(|h| {
        h.values()
            .any(|v| v.as_str().unwrap_or("").contains(needle))
    })
}

/// The `eyJ` scans below are only meaningful if the scan helper can see a planted value, and
/// `has_header` a planted name (no cluster needed).
#[test]
fn the_header_scan_helpers_see_what_they_are_asked_to_find() {
    let call = json!({"headers": {"Authorization": "Bearer eyJabc.def.ghi", "x-other": "v"}});
    assert!(any_header_value_contains(&call, "eyJ"));
    assert!(!any_header_value_contains(&call, "zzz"));
    assert!(has_header(&call, "authorization"), "case-insensitive");
    assert!(!has_header(&call, "x-api-key"));
}

/// `sub` claim of a JWT (payload only, signature NOT checked -- a test-side peek).
fn jwt_sub(token: &str) -> Option<String> {
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .ok()?;
    let v: Value = serde_json::from_slice(&bytes).ok()?;
    v["sub"].as_str().map(str::to_string)
}

fn last_delegation() -> Result<Option<String>> {
    let pf = PortForward::start("capability-summarise", 8080)?;
    let v: Value = reqwest::blocking::get(format!(
        "http://127.0.0.1:{}/debug/last-delegation",
        pf.local_port
    ))
    .context("GET /debug/last-delegation")?
    .json()?;
    Ok(v["token"].as_str().map(str::to_string))
}

/// What the seed declares for `summarise`.
#[derive(Clone, Copy)]
enum SeedUses {
    /// `{"llm":true}`: delegation minted, gateway call allowed.
    Llm,
    /// `{"capabilities":["echo"]}`: non-empty (so a delegation IS minted) but no `llm`.
    EchoOnly,
    /// No flag: `uses` reset to empty -> no delegation minted at all.
    Empty,
}

struct Turn {
    text: String,
    /// HTTP status and full SSE body of the turn's `/message` response, for assert messages.
    status: u16,
    body: String,
    principal: String,
    /// `max(authz_audit.id)` taken after seeding and before the turn: only rows
    /// with a larger id belong to this turn.
    audit_after_id: i64,
    finished: Instant,
}

fn unique_suffix() -> u64 {
    static N: AtomicU64 = AtomicU64::new(0);
    N.fetch_add(1, Ordering::SeqCst)
}

/// Seeds a verified-by-fixture user + channel (the fixture widens the global
/// `unverified-ceiling` with every granted resource, as every other suite relies on),
/// registers `summarise` (with the given `uses`; the seed's
/// `ON CONFLICT ... uses = EXCLUDED.uses` makes every call reset it), drives ONE
/// turn through a locally-run channel-http adapter that makes the model call
/// `summarise`, and returns the terminal text.
fn drive_turn(tag: &str, grants: &[&str], uses: SeedUses) -> Result<Turn> {
    let extra: Vec<&str> = match uses {
        SeedUses::Llm => vec!["--capability-uses", r#"summarise:{"llm":true}"#],
        SeedUses::EchoOnly => vec![
            "--capability-uses",
            r#"summarise:{"capabilities":["echo"]}"#,
        ],
        SeedUses::Empty => vec![],
    };
    drive_turn_with(
        tag,
        grants,
        &[("summarise", SUMMARISE_ENDPOINT, &[])],
        &extra,
        r#"CALL_TOOL:summarise__summarise:{"text":"the quick brown fox"}"#,
    )
}

fn drive_turn_with(
    tag: &str,
    grants: &[&str],
    capabilities: &[(&str, &str, &[&str])],
    extra_args: &[&str],
    text: &str,
) -> Result<Turn> {
    summarise_ready()?;
    let _ = ring();
    let channel = format!("http-e2e-comp-{tag}");
    let user = format!("comp-user-{tag}");
    let credential =
        seed_e2e_fixture_with_capability_and(&channel, &user, grants, capabilities, extra_args)?;
    let principal = principal_uuid(&user)?;
    let audit_after_id: i64 = psql_scalar("SELECT coalesce(max(id), 0) FROM authz_audit")?
        .parse()
        .context("max(authz_audit.id)")?;
    let credential_file = write_file(&format!("cred-{tag}"), &credential);
    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start(
        &binary,
        &format!("http://127.0.0.1:{}", coord_pf.local_port),
        &channel,
        &credential_file,
    )?;
    // A fresh conversation + idempotency key per call: a repeated `drive_turn` with the
    // same tag in one process must be a NEW turn, not a deduplicated replay.
    let n = unique_suffix();
    let resp = reqwest::blocking::Client::new()
        .post(format!("http://{}/message", adapter.http_addr))
        .json(&json!({
            "user": "e2e-user", "conversation": format!("conv-{tag}-{n}-{}", std::process::id()),
            "text": text,
            "idempotency_key": format!("turn-{tag}-{n}-{}", std::process::id())
        }))
        .timeout(Duration::from_secs(90))
        .send()
        .context("POST /message failed")?;
    let status = resp.status().as_u16();
    let body = resp.text().context("reading SSE body")?;
    let done = parse_sse_events(&body)
        .into_iter()
        .last()
        .unwrap_or_else(|| panic!("no SSE events: {body}"));
    Ok(Turn {
        text: done["text"].as_str().unwrap_or_default().to_string(),
        status,
        body,
        principal,
        audit_after_id,
        finished: Instant::now(),
    })
}

/// Audit rows for this turn: `id > turn.audit_after_id` AND the turn's principal (unique per
/// test user), so reruns and other tests never leak in.
fn audit_rows(turn: &Turn, resource: &str, verdict: &str, via: &str) -> Result<i64> {
    Ok(psql_scalar(&format!(
        "SELECT count(*) FROM authz_audit WHERE id > {} AND principal = '{}' AND resource = '{resource}' AND verdict = '{verdict}' AND via = '{via}'",
        turn.audit_after_id, turn.principal
    ))?
    .parse()?)
}

/// Asserts exactly `want` audit rows for this turn, naming the principal, resource, verdict and
/// the turn's SSE body in the failure so an audit miss is diagnosable (`why` says what it pins).
fn assert_audit_rows(
    turn: &Turn,
    resource: &str,
    verdict: &str,
    via: &str,
    want: i64,
    why: &str,
) -> Result<()> {
    let got = audit_rows(turn, resource, verdict, via)?;
    assert_eq!(
        got, want,
        "{why}: {got} `{verdict}` audit row(s) for principal {} on {resource} via {via} (want {want}); SSE body: {}",
        turn.principal, turn.body
    );
    Ok(())
}

/// Same for a principal not tied to a `Turn` (service mode): rows after `after_id`.
fn audit_rows_since(
    after_id: i64,
    principal: &str,
    resource: &str,
    verdict: &str,
    via: &str,
) -> Result<i64> {
    Ok(psql_scalar(&format!(
        "SELECT count(*) FROM authz_audit WHERE id > {after_id} AND principal = '{principal}' AND resource = '{resource}' AND verdict = '{verdict}' AND via = '{via}'"
    ))?
    .parse()?)
}

fn audit_high_water() -> Result<i64> {
    psql_scalar("SELECT coalesce(max(id), 0) FROM authz_audit")?
        .parse()
        .context("max(authz_audit.id)")
}

// ---------- admin session (service tokens, roles, disable/enable) ----------

struct Admin {
    binary: std::path::PathBuf,
    addr: String,
    token: String,
    _pf: Vec<PortForward>,
}

impl Admin {
    fn start(tag: &str) -> Result<Admin> {
        let _ = ring();
        let pg_pf = PortForward::start("postgres", 5432)?;
        let database_url = format!(
            "postgres://kubeclaw:kubeclaw-e2e-password@127.0.0.1:{}/kubeclaw",
            pg_pf.local_port
        );
        let (username, password) = (
            format!("comp-admin-{tag}"),
            "correct-horse-battery-comp-e2e",
        );
        // Idempotent rerun: `--if-missing` (fixed password, same as `mint_channel_token_via_cli`).
        seed_local_admin_if_missing(&database_url, &username, password)
            .context("seeding the composition admin")?;
        let admin_pf = PortForward::start("coordinator", 9002)?;
        let addr = format!("http://127.0.0.1:{}", admin_pf.local_port);
        let binary = admin_cli_binary()?;
        let (ok, token, stderr) = run_admin_cli(
            &binary,
            &addr,
            &["login", "--username", &username, "--password-stdin"],
            Some(&format!("{password}\n")),
        )?;
        if !ok {
            bail!("kubeclaw-admin login failed: {stderr}");
        }
        Ok(Admin {
            binary,
            addr,
            token,
            _pf: vec![pg_pf, admin_pf],
        })
    }

    fn cli_raw(&self, args: &[&str]) -> Result<(bool, String, String)> {
        let mut full: Vec<&str> = args.to_vec();
        full.extend(["--token", &self.token]);
        run_admin_cli(&self.binary, &self.addr, &full, None)
    }

    fn cli(&self, args: &[&str]) -> Result<String> {
        let (ok, out, stderr) = self.cli_raw(args)?;
        if !ok {
            bail!("kubeclaw-admin {args:?} failed: {stderr}");
        }
        Ok(out)
    }

    /// `capability service-token mint|rotate summarise` -> the token, via `--credential-out`.
    fn service_token(&self, verb: &str, tag: &str) -> Result<String> {
        self.service_token_for("summarise", verb, tag)
    }

    /// The same for an arbitrary capability.
    fn service_token_for(&self, capability: &str, verb: &str, tag: &str) -> Result<String> {
        let out = std::env::temp_dir().join(format!(
            "kubeclaw-e2e-svc-token-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&out);
        let result = self.cli(&[
            "capability",
            "service-token",
            verb,
            capability,
            "--credential-out",
            out.to_str().unwrap(),
        ]);
        let read = std::fs::read_to_string(&out);
        let _ = std::fs::remove_file(&out);
        result?;
        Ok(read
            .context("reading the service token from --credential-out")?
            .trim()
            .to_string())
    }

    /// Registers `summarise` declaring `uses.llm` and grants `svc:summarise` `llm:messages`
    /// (the operator step spec §4.10 describes: `role put` + `binding create --subject svc:<cap>`).
    fn prepare_summarise_service(&self) -> Result<()> {
        self.prepare_summarise_service_with(json!({"llm": true}), "comp-svc-llm", &["llm:messages"])
    }

    /// The same preparation for an arbitrary `uses` declaration and grant set (G4 uses it
    /// with `{"embeddings": true}` and `llm:embeddings` under its own role name).
    fn prepare_summarise_service_with(
        &self,
        uses: Value,
        role_name: &str,
        permissions: &[&str],
    ) -> Result<()> {
        let dig = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let manifest = write_file(
            "summarise-manifest",
            &json!({
                "name": "summarise", "image": format!("ghcr.io/kubeclaw/summarise@sha256:{dig}"),
                "endpoint": SUMMARISE_ENDPOINT, "credentials": [], "hooks": [], "uses": uses
            })
            .to_string(),
        );
        self.cli(&[
            "registry",
            "put",
            "capability",
            "--file",
            manifest.to_str().unwrap(),
        ])?;
        let role = write_file(
            "svc-role",
            &json!({"permissions": permissions
                .iter()
                .map(|r| json!({"verb": "invoke", "resource": r}))
                .collect::<Vec<_>>()})
            .to_string(),
        );
        self.cli(&["role", "put", role_name, "--file", role.to_str().unwrap()])?;
        // A previous (failed) run may have left svc:summarise disabled, which makes mint
        // refuse with 409. `enable` is idempotent; it fails only if the principal does not
        // exist yet (first ever run), which is fine -- mint below creates it.
        let _ = self.cli_raw(&["user", "enable", "svc:summarise"]);
        let _ = self.service_token("mint", "prep")?; // creates svc:summarise (idempotent)
                                                     // Refill svc:summarise's gateway buckets (every kind) to full: the defaults are 60/h and
                                                     // ~8 reruns an hour would otherwise turn the 200 controls into 429s. The admin `quota set`
                                                     // CLI cannot do this (an update keeps the current token count), so it is a direct UPDATE.
        let tag = psql_scalar(
            "UPDATE quota_bucket SET tokens = capacity, updated_at = now() \
             WHERE principal = (SELECT id FROM \"user\" WHERE username = 'svc:summarise')",
        )?;
        let refilled: u64 = tag
            .strip_prefix("UPDATE ")
            .and_then(|n| n.parse().ok())
            .with_context(|| format!("unexpected psql tag for the bucket refill: {tag:?}"))?;
        ensure!(
            refilled >= 1,
            "the mint ensures svc:summarise's buckets, so the refill must hit at least one row (psql tag {tag:?})"
        );
        // `binding create` is create-only; an "already bound" failure on a re-run is fine.
        let _ = self.cli_raw(&[
            "binding",
            "create",
            "--role",
            role_name,
            "--subject-kind",
            "user",
            "--subject",
            "svc:summarise",
        ]);
        Ok(())
    }
}

/// POST `{broker}/kubeclaw-gateway/v1/messages` through a port-forward to the BROKER (never the
/// coordinator: workloads only reach the gateway through the broker passthrough route).
fn gateway_post(token: &str) -> Result<(u16, Value)> {
    let pf = PortForward::start("broker", 8443)?;
    let resp = reqwest::blocking::Client::new()
        .post(format!(
            "http://127.0.0.1:{}/kubeclaw-gateway/v1/messages",
            pf.local_port
        ))
        .header("x-api-key", token)
        .json(&json!({"model": MODEL, "max_tokens": 16, "messages": [{"role": "user", "content": "background hello"}]}))
        .timeout(Duration::from_secs(30))
        .send()
        .context("POST through the broker's kubeclaw-gateway route")?;
    let status = resp.status().as_u16();
    Ok((status, resp.json::<Value>().unwrap_or(Value::Null)))
}

const EMBED_MODEL: &str = "fake-embed-1";
const USES_ECHO_EMBEDDINGS: &str = r#"echo:{"embeddings":true}"#;
const USES_ECHO_LLM_ONLY: &str = r#"echo:{"llm":true}"#;

/// POST `{broker}/kubeclaw-gateway{path}` through a port-forward to the BROKER (never the
/// coordinator), with exactly the given headers; the body is returned as TEXT (a stream is SSE).
fn gateway_post_raw(
    path: &str,
    headers: &[(&str, &str)],
    body: &Value,
) -> Result<(u16, String, reqwest::header::HeaderMap)> {
    let pf = PortForward::start("broker", 8443)?;
    let mut req = reqwest::blocking::Client::new()
        .post(format!(
            "http://127.0.0.1:{}/kubeclaw-gateway{path}",
            pf.local_port
        ))
        .json(body)
        .timeout(Duration::from_secs(30));
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let resp = req
        .send()
        .with_context(|| format!("POST {path} through the broker's kubeclaw-gateway route"))?;
    let status = resp.status().as_u16();
    let h = resp.headers().clone();
    let raw = resp
        .text()
        .with_context(|| format!("reading the {path} response body"))?;
    Ok((status, raw, h))
}

fn gateway_post_json(
    path: &str,
    headers: &[(&str, &str)],
    body: &Value,
) -> Result<(u16, Value, reqwest::header::HeaderMap)> {
    let (status, raw, h) = gateway_post_raw(path, headers, body)?;
    let v = serde_json::from_str::<Value>(&raw)
        .with_context(|| format!("{path} response (HTTP {status}) is not JSON: {raw}"))?;
    Ok((status, v, h))
}

fn gateway_post_embeddings(
    headers: &[(&str, &str)],
    body: &Value,
) -> Result<(u16, Value, reqwest::header::HeaderMap)> {
    gateway_post_json("/v1/embeddings", headers, body)
}

/// Re-enables `svc:summarise` on drop, so an `Err`/panic between disable and enable can never
/// leave the shared principal disabled for the next test or rerun.
struct Reenable<'a>(&'a Admin);

impl Drop for Reenable<'_> {
    fn drop(&mut self) {
        let _ = self.0.cli_raw(&["user", "enable", "svc:summarise"]);
    }
}

fn error_message(v: &Value) -> String {
    v["error"]["message"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

// ---------- 1. positive: a turn ----------

/// The user holds `capability:summarise` and `llm:messages`; `summarise` declares `uses.llm`.
/// The capability answers a turn using the mock LLM; the audit shows the user-via-capability
/// row; the mock LLM saw exactly the turn's own two calls plus the ONE nested call.
#[test]
fn a_turn_calls_the_llm_through_the_gateway_and_is_audited_user_via_capability() -> Result<()> {
    summarise_ready()?;
    let _ = ring();
    let before = llm_calls()?;
    let turn = drive_turn(
        "pos",
        &["capability:summarise", "llm:messages"],
        SeedUses::Llm,
    )?;
    assert!(
        turn.text.contains("the quick brown fox"),
        "the capability's LLM-backed result must come back through the turn: {:?} (HTTP {}, SSE body: {})",
        turn.text,
        turn.status,
        turn.body
    );
    assert_eq!(
        audit_rows(&turn, "llm:messages", "allow", "capability:summarise")?,
        1,
        "exactly one nested decision for this turn, attributed user-via-capability"
    );
    // Turn LLM call #1 (CALL_TOOL) + the nested call + turn LLM call #2 = 3 upstream calls.
    let delta = &calls_since(before)?;
    assert_eq!(
        delta.len(),
        3,
        "the mock LLM must see the two turn calls plus exactly ONE nested call: {delta:#?}"
    );
    // The nested call is the middle one: the turn's first call returned the tool_use that
    // caused it, and the turn's second call only happens after its result.
    let nested = &delta[1];
    let delegation = last_delegation()?.context("the capability saw no delegation token")?;
    assert_eq!(
        jwt_sub(&delegation).as_deref(),
        Some(turn.principal.as_str()),
        "control: the delegation the capability received is THIS turn's user's"
    );
    assert!(
        any_header_value_contains(nested, FAKE_ANTHROPIC_KEY),
        "the nested call must carry the broker-stamped provider credential: {nested:#?}"
    );
    assert!(
        !has_header(nested, "x-kubeclaw-delegation"),
        "no delegation header may reach the upstream: {nested:#?}"
    );
    assert!(
        !any_header_value_contains(nested, &delegation),
        "the caller's delegation token must never reach the upstream: {nested:#?}"
    );
    Ok(())
}

// ---------- 2. positive: background (service mode) ----------

#[test]
fn a_minted_service_token_drives_the_same_call_without_any_turn() -> Result<()> {
    summarise_ready()?;
    let admin = Admin::start("bg")?;
    admin.prepare_summarise_service()?;
    let token = admin.service_token("mint", "bg")?;
    let audit_before = audit_high_water()?;
    let before = llm_calls()?;
    let (status, v) = gateway_post(&token)?;
    assert_eq!(status, 200, "{v}");
    let delta = &calls_since(before)?;
    assert_eq!(
        delta.len(),
        1,
        "exactly one upstream call, no turn involved: {delta:#?}"
    );
    let svc = principal_uuid("svc:summarise")?;
    assert_eq!(
        jwt_sub(&token).as_deref(),
        Some(svc.as_str()),
        "control: the token is for svc:summarise"
    );
    assert_eq!(
        audit_rows_since(
            audit_before,
            &svc,
            "llm:messages",
            "allow",
            "capability:summarise"
        )?,
        1,
        "one service-mode decision attributed svc:summarise via capability:summarise"
    );
    // The upstream saw the coordinator's stamped credential and NOT the service token.
    assert!(any_header_value_contains(&delta[0], FAKE_ANTHROPIC_KEY));
    assert!(
        !any_header_value_contains(&delta[0], &token),
        "the caller's token must never reach the upstream: {:#?}",
        delta[0]
    );
    Ok(())
}

/// The gateway's `/v1/messages` posts to the path of the provider named `anthropic` (the e2e overlay
/// puts it on `/anthropic/v1/messages`), buffered and streamed; the broker still stamps its own key.
#[test]
fn the_gateway_messages_route_reaches_the_prefixed_provider_path() -> Result<()> {
    summarise_ready()?;
    let admin = Admin::start("prefix")?;
    admin.prepare_summarise_service()?;
    let token = admin.service_token("mint", "prefix")?;
    let before = llm_calls()?;
    let (status, raw, _) = gateway_post_raw(
        "/v1/messages",
        &[("x-api-key", &token)],
        &json!({"model": MODEL, "max_tokens": 17, "messages": [{"role": "user", "content": "prefix buffered"}]}),
    )?;
    assert_eq!(status, 200, "{raw}");
    let (status, raw, headers) = gateway_post_raw(
        "/v1/messages",
        &[("x-api-key", &token)],
        &json!({"model": MODEL, "max_tokens": 18, "stream": true, "messages": [{"role": "user", "content": "prefix streamed"}]}),
    )?;
    assert_eq!(status, 200, "{raw}");
    let ctype = headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(ctype.contains("text/event-stream"), "{ctype}: {raw}");
    let delta: Vec<Value> = calls_since(before)?
        .into_iter()
        .filter(|c| matches!(c["max_tokens"].as_u64(), Some(17) | Some(18)))
        .collect();
    assert_eq!(delta.len(), 2, "one buffered and one streamed call: {delta:#?}");
    for call in &delta {
        assert_eq!(
            call["request_path"].as_str(),
            Some("/anthropic/v1/messages"),
            "{call:#?}"
        );
        assert!(any_header_value_contains(call, FAKE_ANTHROPIC_KEY));
        assert!(
            !any_header_value_contains(call, &token),
            "the caller's token must never reach the upstream: {call:#?}"
        );
    }
    Ok(())
}

// ---------- 3. negatives (each with its positive control) ----------

/// Manifest with a NON-EMPTY `uses` lacking `llm` -> a delegation is minted, the gateway refuses
/// 403 `not_declared`; the mock LLM sees only the turn's own two
/// calls. Control: the same user/grants with `uses.llm` declared (test 1) gets 3 calls.
#[test]
fn uses_without_llm_is_refused_not_declared_and_the_mock_llm_sees_no_nested_call() -> Result<()> {
    summarise_ready()?;
    let _ = ring();
    let before = llm_calls()?;
    let turn = drive_turn(
        "undeclared",
        &["capability:summarise", "llm:messages"],
        SeedUses::EchoOnly,
    )?;
    assert!(
        turn.text.contains("403") && turn.text.contains("not_declared"),
        "{:?} (HTTP {}, SSE body: {})",
        turn.text,
        turn.status,
        turn.body
    );
    assert_eq!(
        llm_delta(before)?,
        2,
        "no nested call: only the turn's own two LLM calls"
    );
    assert_eq!(
        audit_rows(&turn, "llm:messages", "allow", "capability:summarise")?,
        0,
        "no allow row for the refused nested call"
    );
    Ok(())
}

/// The seed's `--capability-uses` is what makes `uses.llm` true, and a re-seed WITHOUT the flag
/// resets it to empty (the reset is load-bearing: without it one test's declaration would leak
/// into the next). With empty `uses` no delegation is minted (spec D5), so the capability answers
/// "no delegation token" and never calls the gateway. declared -> ok, re-seeded empty -> "no
/// delegation token" + zero nested calls, declared again -> ok (which also restores the declared
/// state, so the suite stays re-runnable).
#[test]
fn reseeding_without_capability_uses_resets_uses_to_empty_so_no_delegation_is_minted() -> Result<()>
{
    summarise_ready()?;
    let _ = ring();
    let grants = ["capability:summarise", "llm:messages"];

    let first = drive_turn("reseed", &grants, SeedUses::Llm)?;
    assert!(
        first.text.contains("the quick brown fox"),
        "control: declared -> works: {:?} (HTTP {}, SSE body: {})",
        first.text,
        first.status,
        first.body
    );

    let before_reset = llm_calls()?;
    let reset = drive_turn("reseed", &grants, SeedUses::Empty)?;
    assert!(
        reset.text.contains("no delegation token"),
        "the seed without --capability-uses must reset uses to empty (no delegation minted): {:?} (HTTP {}, SSE body: {})",
        reset.text,
        reset.status,
        reset.body
    );

    assert_eq!(
        llm_delta(before_reset)?,
        2,
        "no nested call after the reset: only the turn's own two LLM calls"
    );
    assert_eq!(
        audit_rows(&reset, "llm:messages", "allow", "capability:summarise")?
            + audit_rows(&reset, "llm:messages", "deny", "capability:summarise")?,
        0,
        "the gateway was never reached, so no gateway decision was audited"
    );

    let restored = drive_turn("reseed", &grants, SeedUses::Llm)?;
    assert!(
        restored.text.contains("the quick brown fox"),
        "declared again -> works again: {:?} (HTTP {}, SSE body: {})",
        restored.text,
        restored.status,
        restored.body
    );
    Ok(())
}

/// The USER lacks `llm:messages` -> 403 `not_permitted`, the mock LLM saw ZERO nested calls,
/// even though the capability declares `uses.llm` (a declaring capability still fails for a
/// user who cannot use the target). Control: test 1 (same capability, user holds the grant).
#[test]
fn a_user_lacking_llm_messages_is_refused_not_permitted_and_the_mock_llm_sees_zero_nested_calls(
) -> Result<()> {
    summarise_ready()?;
    let _ = ring();
    let before = llm_calls()?;
    let turn = drive_turn("noperm", &["capability:summarise"], SeedUses::Llm)?;
    assert!(
        turn.text.contains("403") && turn.text.contains("not_permitted"),
        "{:?} (HTTP {}, SSE body: {})",
        turn.text,
        turn.status,
        turn.body
    );
    assert_eq!(llm_delta(before)?, 2);
    assert!(
        audit_rows(&turn, "llm:messages", "deny", "capability:summarise")? >= 1,
        "the denial is audited with via"
    );
    assert_eq!(
        audit_rows(&turn, "llm:messages", "allow", "capability:summarise")?,
        0
    );
    Ok(())
}

#[test]
fn a_disabled_service_principal_is_refused_and_re_enabling_restores_it() -> Result<()> {
    summarise_ready()?;
    let admin = Admin::start("dis")?;
    admin.prepare_summarise_service()?;
    let token = admin.service_token("mint", "dis")?;
    assert_eq!(gateway_post(&token)?.0, 200, "control: works while enabled");
    let guard = Reenable(&admin);
    admin.cli(&["user", "disable", "svc:summarise"])?;
    let before = llm_calls()?;
    let (status, v) = gateway_post(&token)?;
    // Re-enable explicitly (the guard is the safety net for early returns and panics).
    admin.cli(&["user", "enable", "svc:summarise"])?;
    drop(guard);
    assert_eq!(status, 403, "{v}");
    assert!(error_message(&v).starts_with("principal_disabled"), "{v}");
    assert_eq!(
        llm_delta(before)?,
        0,
        "a refused call must not reach the upstream"
    );
    assert_eq!(
        gateway_post(&token)?.0,
        200,
        "flips back on the next request"
    );
    Ok(())
}

#[test]
fn a_rotated_service_token_old_is_401_new_is_200() -> Result<()> {
    summarise_ready()?;
    let admin = Admin::start("rot")?;
    admin.prepare_summarise_service()?;
    let old = admin.service_token("mint", "rot-old")?;
    assert_eq!(
        gateway_post(&old)?.0,
        200,
        "control: the old token works before rotation"
    );
    let new = admin.service_token("rotate", "rot-new")?;
    let before = llm_calls()?;
    let (status, v) = gateway_post(&old)?;
    assert_eq!(status, 401, "{v}");
    assert!(error_message(&v).starts_with("token_revoked"), "{v}");
    assert_eq!(
        llm_delta(before)?,
        0,
        "a revoked token must not reach the upstream"
    );
    assert_eq!(gateway_post(&new)?.0, 200, "the new token works");
    Ok(())
}

/// A turn token captured DURING the turn (the capability exposes it for this test) and replayed
/// AFTER the turn, still inside its `exp` -> 401 `turn_ended`. Control: that same token worked
/// during the turn (the turn's own result carries the LLM reply produced with it).
#[test]
fn a_turn_token_replayed_after_the_turn_is_401_turn_ended_within_its_exp() -> Result<()> {
    summarise_ready()?;
    let _ = ring();
    let before_turn = llm_calls()?;
    let turn = drive_turn(
        "replay",
        &["capability:summarise", "llm:messages"],
        SeedUses::Llm,
    )?;
    assert_eq!(
        llm_delta(before_turn)?,
        3,
        "positive control: the nested call happened in-turn (two turn calls + one nested)"
    );
    assert!(
        turn.text.contains("the quick brown fox"),
        "control: the token worked DURING the turn: {:?} (HTTP {}, SSE body: {})",
        turn.text,
        turn.status,
        turn.body
    );
    let token = last_delegation()?.context("capability saw no delegation")?;
    assert_eq!(
        jwt_sub(&token).as_deref(),
        Some(turn.principal.as_str()),
        "the captured token must be THIS turn's, not a stale one from another test"
    );
    if turn.finished.elapsed() > Duration::from_secs(20) {
        bail!("HARNESS_SLOW: more than 20 s since the turn ended; the replay could be refused for expiry, not for turn_ended");
    }
    // `on_turn_post` runs after the SSE end is sent, so the token may stay live for a moment
    // after the client saw the end: poll (bounded) until the gateway stops answering 200.
    let before_replay = llm_calls()?;
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut accepted = 0usize;
    let (status, body) = loop {
        let (status, body) = gateway_post(&token)?;
        if status != 200 {
            break (status, body);
        }
        accepted += 1;
        if Instant::now() >= deadline {
            bail!("the turn token was still accepted (200) {accepted} times, 10 s after the turn ended");
        }
        std::thread::sleep(Duration::from_millis(300));
    };
    assert_eq!(status, 401, "{body} (accepted {accepted} replays first)");
    assert!(
        error_message(&body).starts_with("turn_ended"),
        "must be turn_ended (not a verify failure): {body}"
    );
    assert_eq!(
        llm_delta(before_replay)?,
        accepted,
        "only the replays answered 200 may reach the upstream; the refused one must not"
    );
    Ok(())
}

/// The BROKER refuses a delegation token on its credential path: `x-kubeclaw-token: <delegation>` to a
/// credentialled route is rejected and the upstream's stamped secret never appears. Control: a real
/// broker token to the same route works and DOES show the stamped secret.
#[test]
fn the_broker_refuses_a_delegation_token_on_a_credentialled_route() -> Result<()> {
    summarise_ready()?;
    let admin = Admin::start("brk")?;
    admin.prepare_summarise_service()?;
    let delegation = admin.service_token("mint", "brk")?;
    let ring = ring();
    let broker_token = mint(
        ring,
        "e2e-workload",
        "e2e-principal",
        &["echo-credentialed"],
        60,
    )?;
    let pf = PortForward::start("broker", 8443)?;
    let url = format!(
        "http://127.0.0.1:{}/echo-credentialed/headers",
        pf.local_port
    );
    let client = reqwest::blocking::Client::new();
    let ok = client
        .get(&url)
        .header("x-kubeclaw-token", &broker_token)
        .send()?;
    assert_eq!(
        ok.status().as_u16(),
        200,
        "control: a real broker token reaches the upstream"
    );
    assert!(
        ok.text()?
            .to_lowercase()
            .contains(&ECHO_REAL_SECRET.to_lowercase()),
        "control: the upstream saw the stamped credential"
    );
    let refused = client
        .get(&url)
        .header("x-kubeclaw-token", &delegation)
        .send()?;
    let status = refused.status().as_u16();
    let body = refused.text()?;
    assert!(
        status == 401 || status == 403,
        "a delegation token must be refused by the broker, got {status}: {body}"
    );
    assert!(
        !body
            .to_lowercase()
            .contains(&ECHO_REAL_SECRET.to_lowercase()),
        "the upstream must have seen nothing: {body}"
    );
    Ok(())
}

// ---------- network: a T3 pod cannot reach 9003 directly; only the broker can ----------

/// Deletes the probe Job and its token Secret when the probe ends (any exit path). A SIGKILLed
/// run can leave the probe Secret until the next run overwrites it.
struct ProbeCleanup<'a>(&'a str);

impl Drop for ProbeCleanup<'_> {
    fn drop(&mut self) {
        for kind in ["job", "secret"] {
            let _ = kubectl(&[
                "delete",
                kind,
                self.0,
                "-n",
                NAMESPACE,
                "--ignore-not-found",
                "--wait=false",
            ]);
        }
    }
}

fn probe_manifest(name: &str, labelled: bool, script: &str, with_token: bool) -> String {
    let token_env = if with_token {
        format!(
            "          env:\n            - name: PROBE_TOKEN\n              valueFrom:\n                secretKeyRef:\n                  name: {name}\n                  key: token\n"
        )
    } else {
        String::new()
    };
    let labels = if labelled {
        "      labels:\n        kubeclaw.io/workload: \"true\"\n"
    } else {
        ""
    };
    let script_block: String = script
        .lines()
        .map(|l| format!("              {l}\n"))
        .collect();
    format!(
        "apiVersion: batch/v1\nkind: Job\nmetadata:\n  name: {name}\n  namespace: {ns}\nspec:\n  backoffLimit: 0\n  activeDeadlineSeconds: 90\n  ttlSecondsAfterFinished: 300\n  template:\n    metadata:\n{labels}    spec:\n      restartPolicy: Never\n      automountServiceAccountToken: false\n      dnsPolicy: \"None\"\n      dnsConfig:\n        nameservers: [\"10.96.0.53\"]\n      containers:\n        - name: probe\n          image: curlimages/curl:8.10.1\n          command: [\"/bin/sh\", \"-c\"]\n          args:\n            - |\n{script_block}{token_env}",
        ns = NAMESPACE
    )
}

/// Runs a probe (a standing pod, or the Job canary). `token`, when given, reaches the script only as `$PROBE_TOKEN` (exec env, or a
/// Secret named like the Job on the Job path; never embedded in the Job spec).
fn run_probe(name: &str, labelled: bool, script: &str, token: Option<&str>) -> Result<String> {
    let labels: &[(&str, &str)] = if labelled { &[("kubeclaw.io/workload", "true")] } else { &[] };
    let spec = support::ProbeSpec::curl(labels, true);
    let env: Vec<(&str, &str)> = token.map(|t| ("PROBE_TOKEN", t)).into_iter().collect();
    support::probe(&spec, script, &env, || run_probe_job(name, labelled, script, token))
}

/// The Job path of `run_probe` (the admission canary): applies the Secret and Job, waits, returns the Job's log.
fn run_probe_job(name: &str, labelled: bool, script: &str, token: Option<&str>) -> Result<String> {
    let _ = kubectl(&[
        "delete",
        "job",
        name,
        "-n",
        NAMESPACE,
        "--ignore-not-found",
        "--wait=true",
    ]);
    let _cleanup = ProbeCleanup(name);
    if let Some(t) = token {
        kubectl_apply(&format!(
            "apiVersion: v1\nkind: Secret\nmetadata:\n  name: {name}\n  namespace: {NAMESPACE}\ntype: Opaque\nstringData:\n  token: {}\n",
            serde_json::to_string(t)?
        ))?;
    }
    kubectl_apply(&probe_manifest(name, labelled, script, token.is_some()))?;
    let deadline = Instant::now() + Duration::from_secs(120);
    while !job_succeeded(name)? {
        if Instant::now() >= deadline {
            let describe = kubectl(&["describe", "job", name, "-n", NAMESPACE])
                .unwrap_or_else(|e| format!("(describe failed: {e})"));
            let logs = kubectl(&["logs", "-n", NAMESPACE, &format!("job/{name}")])
                .unwrap_or_else(|e| format!("(logs failed: {e})"));
            bail!("HARNESS_BROKEN: probe job {name} did not finish\n--- describe ---\n{describe}\n--- logs ---\n{logs}");
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    kubectl(&["logs", "-n", NAMESPACE, &format!("job/{name}")])
}

fn kv(logs: &str, key: &str) -> Option<String> {
    logs.lines()
        .find_map(|l| l.strip_prefix(&format!("{key}=")))
        .map(|v| v.trim().to_string())
}

/// A T3 pod (workload-labelled: egress = broker + DNS only) cannot name `coordinator:9003` (curl exit 28 =
/// Cilium's silent drop), while the SAME request through `broker/kubeclaw-gateway/…` with a valid token
/// succeeds (positive control). A plain pod WITHOUT egress restrictions is refused at 9003 by the new
/// ingress policy AND, since #7, refused at 9002 too (admin port: only `kubeclaw.io/admin-client` pods; see
/// admin_port_policy.rs).
///
/// Mutation 15's live counterpart: widening `coordinator-gateway-ingress` to any source turns
/// `NONBROKER_9003_EXIT` from 28 into 0.
#[test]
fn a_t3_pod_cannot_reach_9003_directly_and_9003_admits_only_the_broker() -> Result<()> {
    summarise_ready()?;
    let admin = Admin::start("net")?;
    admin.prepare_summarise_service()?;
    let token = admin.service_token("mint", "net")?;
    let body = format!(
        r#"{{"model":"{MODEL}","max_tokens":16,"messages":[{{"role":"user","content":"net probe"}}]}}"#
    );
    let t3 = format!(
        "curl -s -o /dev/null -w 'DIRECT_EXIT=%{{exitcode}}\\n' --max-time 5 http://coordinator.{NAMESPACE}.svc.cluster.local:9003/healthz\n\
         curl -s -o /dev/null -w 'VIA_BROKER_CODE=%{{http_code}}\\n' --max-time 20 -H \"x-api-key: $PROBE_TOKEN\" -H 'content-type: application/json' -d '{body}' http://broker.{NAMESPACE}.svc.cluster.local:8443/kubeclaw-gateway/v1/messages\n\
         true\n"
    );
    let logs = run_probe("comp-probe-t3", true, &t3, Some(&token))?;
    assert_eq!(
        kv(&logs, "DIRECT_EXIT").as_deref(),
        Some("28"),
        "a T3 pod must not reach coordinator:9003 directly (timeout = policy drop): {logs}"
    );
    assert_eq!(
        kv(&logs, "VIA_BROKER_CODE").as_deref(),
        Some("200"),
        "control: the same request through the broker route succeeds: {logs}"
    );

    let plain = format!(
        "curl -s -o /dev/null -w 'NONBROKER_9003_EXIT=%{{exitcode}}\\n' --max-time 5 http://coordinator.{NAMESPACE}.svc.cluster.local:9003/healthz\n\
         curl -s -o /dev/null -w 'NONBROKER_9002_EXIT=%{{exitcode}}\\n' --max-time 5 http://coordinator.{NAMESPACE}.svc.cluster.local:9002/v1/session\n\
         true\n"
    );
    let logs = run_probe("comp-probe-plain", false, &plain, None)?;
    assert_eq!(
        kv(&logs, "NONBROKER_9003_EXIT").as_deref(),
        Some("28"),
        "9003 admits only the broker: {logs}"
    );
    assert_eq!(
        kv(&logs, "NONBROKER_9002_EXIT").as_deref(),
        Some("28"),
        "9002 (admin) admits only pods labelled kubeclaw.io/admin-client (#7; see admin_port_policy.rs): {logs}"
    );
    Ok(())
}

// ---------- cycle 2: capability -> /mcp -> capability ----------

const ECHO_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";

fn echo_ready() -> Result<()> {
    let _ = ring();
    if wait_for_deployment("capability-echo", Duration::from_secs(120)) != RolloutOutcome::Ready {
        bail!("HARNESS_BROKEN: deployment/capability-echo never became Ready");
    }
    Ok(())
}

/// capability-echo pod identity (name/uid/restartCount): a restart wipes earlier log lines, which
/// would make a delta vacuous.
fn echo_pod_identity() -> Result<String> {
    kubectl(&[
        "-n",
        NAMESPACE,
        "get",
        "pods",
        "-l",
        "app=capability-echo",
        "-o",
        "jsonpath={range .items[*]}{.metadata.name}/{.metadata.uid}/{.status.containerStatuses[0].restartCount};{end}",
    ])
}

/// How many `tools/call` dials of echo's `echo` tool capability-echo logged for `principal`
/// (bare UUID, ANSI stripped, quotes dropped so `method="tools/call"` and `method=tools/call`
/// both match). `tools/list` dials (the turn loop makes one per usable capability per turn) and
/// hook calls are excluded.
fn echo_dials(principal: &str) -> Result<usize> {
    let logs = kubectl(&[
        "-n",
        NAMESPACE,
        "logs",
        "deployment/capability-echo",
        "--tail=-1",
    ])?;
    Ok(strip_ansi_codes(&logs)
        .lines()
        .map(|l| l.replace('"', ""))
        .filter(|l| {
            let toks: Vec<&str> = l.split_whitespace().collect();
            toks.contains(&"method=tools/call")
                && toks.contains(&"tool=echo")
                && toks.contains(&format!("principal={principal}").as_str())
        })
        .count())
}

/// A before-snapshot of echo's dial count for a principal plus the pod identity; `delta` bails
/// HARNESS_BROKEN if the pod changed (restart / reschedule) since, never returning a vacuous delta.
struct EchoWatch {
    pod: String,
    before: usize,
}

impl EchoWatch {
    /// `principal` is `None` when the principal does not exist yet (so it has no log lines).
    fn start(principal: Option<&str>) -> Result<EchoWatch> {
        let pod = echo_pod_identity()?;
        let before = match principal {
            Some(p) => echo_dials(p)?,
            None => 0,
        };
        Ok(EchoWatch { pod, before })
    }

    fn delta(&self, principal: &str) -> Result<usize> {
        let after = echo_dials(principal)?;
        let pod = echo_pod_identity()?;
        if pod != self.pod || after < self.before {
            bail!(
                "HARNESS_BROKEN: capability-echo restarted/changed during the test ({} -> {pod}); log delta is meaningless",
                self.pod
            );
        }
        Ok(after - self.before)
    }
}

/// The deployed coordinator's gateway max depth (`KUBECLAW_GATEWAY_MAX_DEPTH`, default 3).
fn gateway_max_depth() -> Result<u8> {
    let v = kubectl(&[
        "-n",
        NAMESPACE,
        "get",
        "deploy",
        "coordinator",
        "-o",
        "jsonpath={.spec.template.spec.containers[0].env[?(@.name==\"KUBECLAW_GATEWAY_MAX_DEPTH\")].value}",
    ])?;
    let v = v.trim();
    if v.is_empty() {
        Ok(3)
    } else {
        v.parse().with_context(|| {
            format!("HARNESS_BROKEN: unparseable KUBECLAW_GATEWAY_MAX_DEPTH {v:?}")
        })
    }
}

const USES_ECHO: &str = r#"summarise:{"llm":true,"capabilities":["echo"]}"#;
const USES_LLM_ONLY: &str = r#"summarise:{"llm":true}"#;

/// A turn in which the model calls `summarise_via_echo`; `uses` is the `--capability-uses` value.
/// Returns the turn and an `EchoWatch` snapshotted BEFORE it.
fn echo_turn(tag: &str, grants: &[&str], uses: &str) -> Result<(Turn, EchoWatch)> {
    echo_ready()?;
    // The seed (inside `drive_turn_with`) recreates the user with a fresh UUID, so there is no
    // prior log line for it: the "before" count is 0 by construction.
    let watch = EchoWatch::start(None)?;
    let extra = ["--capability-uses", uses];
    let turn = drive_turn_with(
        tag,
        grants,
        &[
            ("summarise", SUMMARISE_ENDPOINT, &[]),
            ("echo", ECHO_ENDPOINT, &[]),
        ],
        &extra,
        r#"CALL_TOOL:summarise__summarise_via_echo:{"text":"relay me"}"#,
    )?;
    Ok((turn, watch))
}

const FULL_GRANTS: &[&str] = &["capability:summarise", "capability:echo", "llm:messages"];

/// Positive: capability -> `/mcp` -> capability. `capability-echo` verified the CHARGED principal's
/// identity (the human), not the calling capability's; the audit shows the user-via-capability row.
#[test]
fn a_capability_calls_another_capability_through_the_gateways_mcp() -> Result<()> {
    echo_ready()?;
    let (turn, watch) = echo_turn("mcp-pos", FULL_GRANTS, USES_ECHO)?;
    assert!(
        turn.text.contains("relay me")
            && turn
                .text
                .contains(&format!("verified principal: {}", turn.principal)),
        "echo must have verified the charged principal's identity: {:?}",
        turn.text
    );
    assert_eq!(
        audit_rows(&turn, "capability:echo", "allow", "capability:summarise")?,
        1
    );
    assert!(
        watch.delta(&turn.principal)? >= 1,
        "capability-echo really handled a tools/call for this principal during the turn"
    );
    Ok(())
}

/// `uses` lacks `echo` although `echo` IS registered -> audited 403 `not_declared`;
/// `capability-echo` is never dialled for this principal. Control: with `echo` declared the
/// same shape of turn IS dialled (so the dial counter can see a dial).
#[test]
fn an_undeclared_capability_is_refused_through_mcp_and_the_callee_is_never_dialled() -> Result<()> {
    let (turn, watch) = echo_turn("mcp-undecl", FULL_GRANTS, USES_LLM_ONLY)?;
    assert!(
        turn.text.contains("403") && turn.text.contains("not_declared"),
        "{:?}",
        turn.text
    );
    assert!(
        audit_rows(&turn, "capability:echo", "deny", "capability:summarise")? >= 1,
        "the not_declared refusal is audited"
    );
    assert_eq!(
        watch.delta(&turn.principal)?,
        0,
        "the callee must not have been dialled for this principal"
    );
    let (ctl, ctl_watch) = echo_turn("mcp-undecl-ctl", FULL_GRANTS, USES_ECHO)?;
    assert!(
        ctl.text.contains("relay me"),
        "control turn must succeed: {:?}",
        ctl.text
    );
    assert!(
        ctl_watch.delta(&ctl.principal)? >= 1,
        "control: the counter sees a dial when echo is declared"
    );
    Ok(())
}

/// The USER lacks `capability:echo` -> 403 `not_permitted` even though the manifest declares it.
#[test]
fn a_user_lacking_the_target_capability_is_refused_through_mcp() -> Result<()> {
    let (turn, watch) = echo_turn(
        "mcp-noperm",
        &["capability:summarise", "llm:messages"],
        USES_ECHO,
    )?;
    assert!(
        turn.text.contains("403") && turn.text.contains("not_permitted"),
        "{:?}",
        turn.text
    );
    assert_eq!(
        watch.delta(&turn.principal)?,
        0,
        "the callee must not have been dialled"
    );
    assert!(audit_rows(&turn, "capability:echo", "deny", "capability:summarise")? >= 1);
    // control: granting the capability makes the same declaration work
    let (ctl, ctl_watch) = echo_turn("mcp-noperm-ctl", FULL_GRANTS, USES_ECHO)?;
    assert!(ctl.text.contains("relay me"), "{:?}", ctl.text);
    assert!(ctl_watch.delta(&ctl.principal)? >= 1);
    Ok(())
}

impl Admin {
    /// `summarise` declares `uses.capabilities: ["echo"]`; `echo` is registered; `svc:summarise` may use it.
    fn prepare_echo_service(&self) -> Result<()> {
        self.prepare_summarise_service()?;
        let dig = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let echo = write_file(
            "echo-manifest",
            &json!({
                "name": "echo", "image": format!("ghcr.io/kubeclaw/echo@sha256:{dig}"),
                "endpoint": ECHO_ENDPOINT, "credentials": [], "hooks": ["kubeclaw/on_turn_pre"]
            })
            .to_string(),
        );
        self.cli(&[
            "registry",
            "put",
            "capability",
            "--file",
            echo.to_str().unwrap(),
        ])?;
        let summarise = write_file(
            "summarise-manifest-2",
            &json!({
                "name": "summarise", "image": format!("ghcr.io/kubeclaw/summarise@sha256:{dig}"),
                "endpoint": SUMMARISE_ENDPOINT, "credentials": [], "hooks": [],
                "uses": {"llm": true, "capabilities": ["echo"]}
            })
            .to_string(),
        );
        self.cli(&[
            "registry",
            "put",
            "capability",
            "--file",
            summarise.to_str().unwrap(),
        ])?;
        let role = write_file(
            "svc-echo-role",
            &json!({"permissions": [{"verb": "invoke", "resource": "capability:echo"}]})
                .to_string(),
        );
        self.cli(&[
            "role",
            "put",
            "comp-svc-echo",
            "--file",
            role.to_str().unwrap(),
        ])?;
        let _ = self.cli_raw(&[
            "binding",
            "create",
            "--role",
            "comp-svc-echo",
            "--subject-kind",
            "user",
            "--subject",
            "svc:summarise",
        ]);
        Ok(())
    }
}

/// On drop, re-registers `summarise` with `uses: {llm: true}` only (what
/// `prepare_summarise_service` does), so the echo `uses` a cycle-2 test registered does not leak.
/// NOT undone: `prepare_echo_service`'s overwrite of the `echo` manifest and the `comp-svc-echo`
/// binding for `svc:summarise` persist (harmless; other suites re-register echo with ON CONFLICT).
struct RestoreSummarise<'a>(&'a Admin);

impl Drop for RestoreSummarise<'_> {
    fn drop(&mut self) {
        if let Err(e) = self.0.prepare_summarise_service() {
            eprintln!("RestoreSummarise: restoring summarise's uses failed: {e:#}");
        }
    }
}

fn mcp_post(token: &str, method: &str, params: Value) -> Result<(u16, Value)> {
    mcp_post_to(None, token, method, params)
}

/// The `/mcp` route: through the broker (`None`), or straight to one coordinator pod's gateway listener (`Some(pod)`).
fn mcp_route(pod: Option<&str>) -> Result<(PortForward, &'static str)> {
    Ok(match pod {
        None => (PortForward::start("broker", 8443)?, "/kubeclaw-gateway/mcp"),
        Some(pod) => (PortForward::start_target(NAMESPACE, &format!("pod/{pod}"), 9003)?, "/mcp"),
    })
}

/// One Ready, not-terminating coordinator pod when the Deployment runs several replicas (the HA profile); `None` for one.
fn pinned_coordinator_pod() -> Result<Option<String>> {
    let replicas: u32 = kubectl(&["-n", NAMESPACE, "get", "deployment/coordinator", "-o", "jsonpath={.spec.replicas}"])?
        .trim()
        .parse()
        .unwrap_or(1);
    if replicas <= 1 {
        return Ok(None);
    }
    let out = kubectl(&[
        "-n",
        NAMESPACE,
        "get",
        "pods",
        "-l",
        "app=coordinator",
        "-o",
        "jsonpath={range .items[*]}{.metadata.name}{\"|\"}{.metadata.deletionTimestamp}{\"|\"}{.status.conditions[?(@.type==\"Ready\")].status}{\"\\n\"}{end}",
    ])?;
    let pod = out
        .lines()
        .filter_map(|l| {
            let mut f = l.split('|');
            let (name, deleting, ready) = (f.next()?, f.next()?, f.next()?);
            (!name.is_empty() && deleting.is_empty() && ready == "True").then(|| name.to_string())
        })
        .min()
        .ok_or_else(|| anyhow::anyhow!("no Ready coordinator pod among {replicas} replicas: {out}"))?;
    Ok(Some(pod))
}

/// [`mcp_post`] through [`mcp_route`].
fn mcp_post_to(pod: Option<&str>, token: &str, method: &str, params: Value) -> Result<(u16, Value)> {
    let (pf, url) = mcp_route(pod)?;
    let resp = reqwest::blocking::Client::new()
        .post(format!("http://127.0.0.1:{}{url}", pf.local_port))
        .header("x-kubeclaw-delegation", token)
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))
        .timeout(Duration::from_secs(30))
        .send()
        .with_context(|| format!("POST {url} ({})", pod.unwrap_or("through the broker")))?;
    let status = resp.status().as_u16();
    Ok((status, resp.json::<Value>().unwrap_or(Value::Null)))
}

/// `tools/list` through the real broker route shows `echo__echo` and NEVER echo's hooks (which
/// `capability-echo` itself does list: `kubeclaw/on_turn_pre`, `kubeclaw/on_attachment`); calling a
/// hook through `/mcp` is refused, while a normal echo tool is callable (control).
#[test]
fn mcp_tools_list_through_the_broker_hides_hooks() -> Result<()> {
    summarise_ready()?;
    echo_ready()?;
    let admin = Admin::start("mcp-list")?;
    let _restore = RestoreSummarise(&admin);
    admin.prepare_echo_service()?;
    let token = admin.service_token("mint", "mcp-list")?;
    let (status, v) = mcp_post(&token, "tools/list", json!({}))?;
    assert_eq!(status, 200, "{v}");
    let names: Vec<String> = v["result"]["tools"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(|t| t["name"].as_str().map(str::to_string))
        .collect();
    assert!(names.contains(&"echo__echo".to_string()), "{names:?}");
    assert!(
        !names
            .iter()
            .any(|n| n.contains("kubeclaw/") || n.contains("kubeclaw.")),
        "hooks must never be listed (either spelling): {names:?}"
    );
    // control: the normal echo tool is callable through the same token
    let (status, v) = mcp_post(
        &token,
        "tools/call",
        json!({"name": "echo__echo", "arguments": {"text": "hook control"}}),
    )?;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["result"]["isError"], false, "{v}");
    assert!(
        v["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .contains("hook control"),
        "{v}"
    );
    // and calling a hook through /mcp is refused
    let (status, v) = mcp_post(
        &token,
        "tools/call",
        json!({"name": "echo__kubeclaw/on_turn_pre", "arguments": {}}),
    )?;
    assert_eq!(status, 403, "{v}");
    assert!(error_message(&v).starts_with("hook_not_callable"), "{v}");
    Ok(())
}

/// The dotted hook spelling is fenced like the slash one: `echo__kubeclaw.on_turn_pre` through `/mcp` is
/// refused with `hook_not_callable`, and so is any other `kubeclaw.`-prefixed name (control: a normal
/// echo tool is callable through the same token).
#[test]
fn a_dotted_hook_name_is_not_callable_through_mcp() -> Result<()> {
    summarise_ready()?;
    echo_ready()?;
    let admin = Admin::start("mcp-dotted")?;
    let _restore = RestoreSummarise(&admin);
    admin.prepare_echo_service()?;
    let token = admin.service_token("mint", "mcp-dotted")?;
    let (status, v) = mcp_post(
        &token,
        "tools/call",
        json!({"name": "echo__echo", "arguments": {"text": "dotted control"}}),
    )?;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["result"]["isError"], false, "{v}");
    for name in ["echo__kubeclaw.on_turn_pre", "echo__kubeclaw.not_a_hook"] {
        let (status, v) = mcp_post(&token, "tools/call", json!({"name": name, "arguments": {}}))?;
        assert_eq!(status, 403, "{name}: {v}");
        assert!(
            error_message(&v).starts_with("hook_not_callable"),
            "{name}: {v}"
        );
    }
    Ok(())
}

/// Depth exceeded: the test holds the shared signing key, so it mints delegation tokens at chosen
/// depths for `svc:summarise` (epoch read from the DB). depth 2 (child depth 3 = max) works; depth 3 is
/// refused at the gateway BEFORE `capability-echo` is dialled.
#[test]
fn the_depth_limit_is_enforced_at_the_gateway_before_the_callee_is_dialled() -> Result<()> {
    summarise_ready()?;
    echo_ready()?;
    let admin = Admin::start("mcp-depth")?;
    let _restore = RestoreSummarise(&admin);
    admin.prepare_echo_service()?;
    let _ = admin.service_token("mint", "mcp-depth")?; // ensures the principal exists
    let svc = principal_uuid("svc:summarise")?;
    let epoch: i32 =
        psql_scalar("SELECT token_epoch FROM \"user\" WHERE username = 'svc:summarise'")?
            .parse()?;
    let token_at = |depth: u8| -> Result<String> {
        ring().mint_delegation(
            &kubeclaw_broker::DelegationClaims { tree: None, cid: None,
                sub: svc.clone(),
                via: "capability:summarise".into(),
                mode: kubeclaw_broker::DelegationMode::Service,
                turn_id: None,
                channel_instance: None,
                conversation_ref: None,
                depth,
                epoch: Some(epoch),
                task_id: None,
                agent_run: None,
                guard_hops: None,
                scope: kubeclaw_broker::ScopeClaim::Unscoped,
            },
            Duration::from_secs(120),
        )
    };
    let call = |t: &str| {
        mcp_post(
            t,
            "tools/call",
            json!({"name": "echo__echo", "arguments": {"text": "depth probe"}}),
        )
    };
    let max = gateway_max_depth()?;
    if max < 2 {
        bail!("HARNESS_BROKEN: KUBECLAW_GATEWAY_MAX_DEPTH={max} leaves no allowed depth to use as the control");
    }
    let watch = EchoWatch::start(Some(&svc))?;
    let (s, v) = call(&token_at(max - 1)?)?;
    assert_eq!(
        s,
        200,
        "control: depth {} is allowed (the callee's token would be depth {max} = max): {v}",
        max - 1
    );
    assert_eq!(v["result"]["isError"], false, "{v}");
    let after_control = watch.delta(&svc)?;
    assert!(
        after_control >= 1,
        "the control call reached capability-echo ({after_control} dials)"
    );
    let (s, v) = call(&token_at(max)?)?;
    assert_eq!(s, 403, "{v}");
    assert!(error_message(&v).starts_with("depth_exceeded"), "{v}");
    assert_eq!(
        watch.delta(&svc)?,
        after_control,
        "capability-echo must NOT be dialled for the refused call"
    );
    Ok(())
}

// ---------- G4: embeddings ----------

/// An operation's env is set only by the e2e overlay (`kubectl apply -k e2e/manifests`, which
/// `cluster-up.sh` runs). A cluster brought up before it would otherwise fail every test of that
/// operation with an opaque `404 operation_not_configured`: fail fast with the instruction.
fn gateway_env_configured(var: &str, what: &str) -> Result<()> {
    let env = kubectl(&[
        "-n",
        NAMESPACE,
        "get",
        "deployment/coordinator",
        "-o",
        "jsonpath={.spec.template.spec.containers[0].env[*].name}",
    ])?;
    if !env.split_whitespace().any(|n| n == var) {
        bail!(
            "the coordinator has no {var}: this cluster predates the {what} overlay -- run \
             `kubectl apply -k e2e/manifests` and restart the broker and coordinator \
             (env names seen: {env})"
        );
    }
    Ok(())
}

/// One OpenAI-shaped gateway operation under e2e: everything that differs between the embeddings
/// and chat tests, so the shared helpers take ONE descriptor instead of positional strings and fn
/// pointers (a third operation is one more const).
struct GatewayOp {
    /// The coordinator env var only the e2e overlay sets for this operation.
    env_var: &'static str,
    /// Names the operation in the "cluster predates the overlay" message.
    what: &'static str,
    /// The `uses` JSON `summarise` is registered with (service mode).
    uses_json: &'static str,
    /// The `--capability-uses` value `echo` is registered with (turn mode).
    uses_flag: &'static str,
    /// The role granted to `svc:summarise`.
    role: &'static str,
    /// The resources that role grants.
    grants: &'static [&'static str],
}

impl GatewayOp {
    fn configured(&self) -> Result<()> {
        gateway_env_configured(self.env_var, self.what)
    }
}

const EMBEDDINGS: GatewayOp = GatewayOp {
    env_var: "KUBECLAW_GATEWAY_EMBEDDINGS_UPSTREAM",
    what: "embeddings",
    uses_json: r#"{"embeddings":true}"#,
    uses_flag: USES_ECHO_EMBEDDINGS,
    role: "comp-svc-emb",
    grants: &["llm:embeddings"],
};

const CHAT: GatewayOp = GatewayOp {
    env_var: "KUBECLAW_GATEWAY_CHAT_UPSTREAM",
    what: "chat",
    uses_json: r#"{"chat":true}"#,
    uses_flag: USES_ECHO_CHAT,
    role: "comp-svc-chat",
    grants: &["llm:chat"],
};

/// A turn in which the model calls one of `echo`'s gateway tools; `uses` is the `--capability-uses`
/// value `echo` is registered with, passed explicitly (the operation's `uses_flag` or
/// `USES_ECHO_LLM_ONLY`).
fn drive_gateway_turn(
    op: &GatewayOp,
    tag: &str,
    grants: &[&str],
    uses: &str,
    text: &str,
) -> Result<Turn> {
    op.configured()?;
    echo_ready()?;
    drive_turn_with(
        tag,
        grants,
        &[("echo", ECHO_ENDPOINT, &[])],
        &["--capability-uses", uses],
        text,
    )
}

fn drive_embed_turn(tag: &str, grants: &[&str], uses: &str, text: &str) -> Result<Turn> {
    drive_gateway_turn(&EMBEDDINGS, tag, grants, uses, text)
}

fn drive_chat_turn(tag: &str, grants: &[&str], uses: &str, text: &str) -> Result<Turn> {
    drive_gateway_turn(&CHAT, tag, grants, uses, text)
}

/// `svc:summarise` registered with the given `uses` only and granted `grants`, plus its minted
/// token. Dropping it removes the role binding it created and re-registers `summarise` with
/// `uses: {llm: true}` (like `RestoreSummarise`), so neither the operation-only manifest nor the
/// operation's grant leaks into later tests.
struct GatewayService {
    admin: Admin,
    token: String,
    /// `svc:summarise`'s principal id.
    svc: String,
    /// The role this service bound to `svc:summarise` (unbound on drop).
    role: String,
}

impl Drop for GatewayService {
    fn drop(&mut self) {
        // A failed unbind only leaves a grant behind (best effort, like RestoreSummarise).
        let _ = self.admin.cli_raw(&[
            "binding",
            "delete",
            "--role",
            &self.role,
            "--subject-kind",
            "user",
            "--subject",
            "svc:summarise",
        ]);
        drop(RestoreSummarise(&self.admin));
    }
}

/// The service for ONE operation (`op`'s uses, role and grants).
fn gateway_service(op: &GatewayOp, tag: &str) -> Result<GatewayService> {
    let uses = serde_json::from_str(op.uses_json).context("the operation's uses_json")?;
    gateway_service_with(&[op], tag, uses, op.role, op.grants)
}

/// The service for several operations at once (`ops` are all checked configured).
fn gateway_service_with(
    ops: &[&GatewayOp],
    tag: &str,
    uses: Value,
    role: &str,
    grants: &[&str],
) -> Result<GatewayService> {
    for op in ops {
        op.configured()?;
    }
    summarise_ready()?;
    let admin = Admin::start(tag)?;
    // The guard exists BEFORE the first mutation, so a failure anywhere below (registry put, mint,
    // principal lookup) still restores `summarise` and unbinds the role.
    let mut svc = GatewayService {
        admin,
        token: String::new(),
        svc: String::new(),
        role: role.to_string(),
    };
    svc.admin
        .prepare_summarise_service_with(uses, role, grants)?;
    svc.token = svc.admin.service_token("mint", tag)?;
    svc.svc = principal_uuid("svc:summarise")?;
    Ok(svc)
}

fn embeddings_service(tag: &str) -> Result<GatewayService> {
    gateway_service(&EMBEDDINGS, tag)
}

/// Sets one of the service principal's buckets to `0` or to its capacity (`tokens` is the SQL
/// expression), refreshing `updated_at` so no refill races the next call. Asserts the UPDATE hit
/// exactly one row (psql `-tAc` prints the command tag): a no-op would otherwise blame the product.
fn set_bucket_tokens(svc: &str, kind: &str, tokens: &str) -> Result<()> {
    let sql = format!(
        "UPDATE quota_bucket SET tokens = {tokens}, updated_at = now() WHERE principal = '{svc}' AND kind = '{kind}'"
    );
    let tag = psql_scalar(&sql)?;
    ensure!(
        tag == "UPDATE 1",
        "expected the {kind} bucket of {svc} to be updated (psql tag {tag:?}): {sql}"
    );
    Ok(())
}

fn bucket_column(svc: &str, kind: &str, column: &str) -> Result<f64> {
    let raw = psql_scalar(&format!(
        "SELECT {column}::float8 FROM quota_bucket WHERE principal = '{svc}' AND kind = '{kind}'"
    ))?;
    raw.parse()
        .with_context(|| format!("no {kind} bucket {column} for {svc} (psql returned {raw:?})"))
}

fn bucket_tokens(svc: &str, kind: &str) -> Result<f64> {
    bucket_column(svc, kind, "tokens")
}

fn bucket_tokens_capacity(svc: &str, kind: &str) -> Result<f64> {
    bucket_column(svc, kind, "capacity")
}

fn set_embedding_tokens(svc: &str, tokens: &str) -> Result<()> {
    set_bucket_tokens(svc, "embedding_call", tokens)
}

fn embed_request() -> Value {
    json!({"model": EMBED_MODEL, "input": ["one", "two", "three"]})
}

/// Turn mode: the capability embeds with its delegation; one `llm:embeddings` allow row
/// attributed user-via-capability; fake-llm saw the turn's two LLM calls plus exactly ONE
/// embeddings call carrying the broker-stamped key and no delegation.
#[test]
fn a_capability_embeds_through_the_gateway_in_turn_mode() -> Result<()> {
    echo_ready()?;
    let before = llm_calls()?;
    let turn = drive_embed_turn(
        "emb-pos",
        &["capability:echo", "llm:embeddings"],
        EMBEDDINGS.uses_flag,
        r#"CALL_TOOL:echo__embed:{"input":["alpha","beta"]}"#,
    )?;
    assert!(
        turn.text.contains("embedded 2 vectors, dim 4"),
        "the capability's embedding result must come back through the turn: {:?} (HTTP {}, SSE body: {})",
        turn.text,
        turn.status,
        turn.body
    );
    assert_audit_rows(
        &turn,
        "llm:embeddings",
        "allow",
        "capability:echo",
        1,
        "exactly one embeddings decision, attributed user-via-capability",
    )?;
    let delta = calls_since(before)?;
    assert_eq!(
        calls_to(&delta, "/v1/messages").len(),
        2,
        "the turn's own two LLM calls: {delta:#?}"
    );
    let emb = calls_to(&delta, "/v1/embeddings");
    assert_eq!(emb.len(), 1, "exactly ONE embeddings call: {delta:#?}");
    assert!(
        any_header_value_contains(emb[0], FAKE_ANTHROPIC_KEY),
        "broker-stamped key: {:#?}",
        emb[0]
    );
    assert!(
        !has_header(emb[0], "x-kubeclaw-delegation"),
        "no delegation header upstream: {:#?}",
        emb[0]
    );
    // A delegation is a JWT (every JWT starts `eyJ`); the stamped key is not: no upstream header
    // VALUE may carry one.
    assert!(
        !any_header_value_contains(emb[0], "eyJ"),
        "no delegation token in any header value: {:#?}",
        emb[0]
    );
    Ok(())
}

/// Service mode: a minted token, no turn; the mint created the default `embedding_call` bucket.
#[test]
fn a_service_token_embeds_through_the_gateway_without_a_turn() -> Result<()> {
    let GatewayService { token, svc, .. } = &embeddings_service("emb-bg")?;
    assert!(
        token.starts_with("eyJ"),
        "premise of the `eyJ` scans: a minted delegation is a JWT"
    );
    // The mint ensured the bucket (its capacity is a deploy knob, so only existence is pinned).
    let cap: f64 = psql_scalar(&format!(
        "SELECT capacity::float8 FROM quota_bucket WHERE principal = '{svc}' AND kind = 'embedding_call'"
    ))?
    .parse()
    .context("the mint must have created the default embedding_call bucket")?;
    assert!(cap > 0.0, "a usable embedding_call bucket: capacity {cap}");
    let audit_before = audit_high_water()?;
    let before = llm_calls()?;
    let (status, v, _) =
        gateway_post_embeddings(&[("x-kubeclaw-delegation", token)], &embed_request())?;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["data"].as_array().map(Vec::len), Some(3), "{v}");
    let delta = calls_since(before)?;
    assert_eq!(
        calls_to(&delta, "/v1/messages").len(),
        0,
        "no turn is involved, so no LLM call: {delta:#?}"
    );
    let emb = calls_to(&delta, "/v1/embeddings");
    assert_eq!(emb.len(), 1, "exactly one embeddings call: {delta:#?}");
    assert!(
        any_header_value_contains(emb[0], FAKE_ANTHROPIC_KEY),
        "broker-stamped key: {:#?}",
        emb[0]
    );
    assert!(
        !any_header_value_contains(emb[0], token),
        "the caller's token must never reach the upstream: {:#?}",
        emb[0]
    );
    assert_eq!(
        audit_rows_since(
            audit_before,
            svc,
            "llm:embeddings",
            "allow",
            "capability:summarise"
        )?,
        1,
        "one service-mode decision attributed svc:summarise via capability:summarise"
    );
    Ok(())
}

/// A user without `llm:embeddings` is refused and the upstream is never called; control: the
/// same turn with the grant embeds.
#[test]
fn embeddings_are_refused_when_not_granted_and_the_upstream_is_never_called() -> Result<()> {
    echo_ready()?;
    let before = llm_calls()?;
    let denied = drive_embed_turn(
        "emb-deny",
        &["capability:echo"],
        EMBEDDINGS.uses_flag,
        r#"CALL_TOOL:echo__embed:{"input":"hello"}"#,
    )?;
    assert!(
        denied.text.contains("not_permitted"),
        "{:?} (SSE body: {})",
        denied.text,
        denied.body
    );
    assert_audit_rows(
        &denied,
        "llm:embeddings",
        "deny",
        "capability:echo",
        1,
        "one audit row",
    )?;
    let delta = calls_since(before)?;
    assert_eq!(
        calls_to(&delta, "/v1/embeddings").len(),
        0,
        "the upstream must never see a refused embedding call: {delta:#?}"
    );
    let before2 = llm_calls()?;
    let allowed = drive_embed_turn(
        "emb-allow",
        &["capability:echo", "llm:embeddings"],
        EMBEDDINGS.uses_flag,
        r#"CALL_TOOL:echo__embed:{"input":"hello"}"#,
    )?;
    assert!(
        allowed.text.contains("embedded 1 vectors"),
        "{:?} (SSE body: {})",
        allowed.text,
        allowed.body
    );
    let delta2 = calls_since(before2)?;
    assert_eq!(
        calls_to(&delta2, "/v1/embeddings").len(),
        1,
        "positive control: {delta2:#?}"
    );
    Ok(())
}

/// A capability that does not declare `uses.embeddings` (it declares only `llm`, so a delegation
/// IS minted) is refused `not_declared` even though the user holds the grant, and the upstream is
/// never called; control: declaring it embeds.
#[test]
fn embeddings_are_refused_not_declared_when_the_capability_omits_uses_embeddings() -> Result<()> {
    echo_ready()?;
    let grants = ["capability:echo", "llm:embeddings"];
    let before = llm_calls()?;
    let undeclared = drive_embed_turn(
        "emb-undecl",
        &grants,
        USES_ECHO_LLM_ONLY,
        r#"CALL_TOOL:echo__embed:{"input":"hello"}"#,
    )?;
    assert!(
        undeclared.text.contains("403") && undeclared.text.contains("not_declared"),
        "{:?} (SSE body: {})",
        undeclared.text,
        undeclared.body
    );
    assert_audit_rows(
        &undeclared,
        "llm:embeddings",
        "deny",
        "capability:echo",
        1,
        "the gateway audits a not_declared refusal as one deny row (same as not_permitted)",
    )?;
    let delta = calls_since(before)?;
    assert_eq!(
        calls_to(&delta, "/v1/embeddings").len(),
        0,
        "the upstream must never see an undeclared embedding call: {delta:#?}"
    );
    let before2 = llm_calls()?;
    let ctl = drive_embed_turn(
        "emb-undecl-ctl",
        &grants,
        EMBEDDINGS.uses_flag,
        r#"CALL_TOOL:echo__embed:{"input":"hello"}"#,
    )?;
    assert!(
        ctl.text.contains("embedded 1 vectors"),
        "control turn must succeed: {:?} (SSE body: {})",
        ctl.text,
        ctl.body
    );
    let delta2 = calls_since(before2)?;
    assert_eq!(
        calls_to(&delta2, "/v1/embeddings").len(),
        1,
        "positive control: {delta2:#?}"
    );
    Ok(())
}

/// The `embedding_call` quota is enforced for a service principal (429 + retry-after) and a
/// refill restores service.
#[test]
fn the_embedding_call_quota_is_enforced_for_a_service_principal() -> Result<()> {
    let GatewayService { token, svc, .. } = &embeddings_service("emb-quota")?;
    let hdr = [("x-kubeclaw-delegation", token.as_str())];
    set_embedding_tokens(svc, "0")?;
    let (status, v, h) = gateway_post_embeddings(&hdr, &embed_request())?;
    assert_eq!(status, 429, "{v}");
    assert_eq!(v["error"]["code"], "quota_exceeded", "{v}");
    assert!(
        h.get("retry-after").is_some(),
        "quota refusals carry retry-after: {h:?}"
    );
    set_embedding_tokens(svc, "capacity")?;
    let (status, v, _) = gateway_post_embeddings(&hdr, &embed_request())?;
    assert_eq!(status, 200, "positive control: refilled: {v}");
    Ok(())
}

// ---------- G4b: chat ----------

const CHAT_MODEL: &str = "fake-chat-1";
const USES_ECHO_CHAT: &str = r#"echo:{"chat":true}"#;

fn chat_service(tag: &str) -> Result<GatewayService> {
    gateway_service(&CHAT, tag)
}

fn chat_request(prompt: &str, stream: bool, include_usage: bool) -> Value {
    let mut b = json!({"model": CHAT_MODEL, "max_completion_tokens": 64,
                       "messages": [{"role": "user", "content": prompt}]});
    if stream {
        b["stream"] = json!(true);
    }
    if include_usage {
        b["stream_options"] = json!({"include_usage": true});
    }
    b
}

/// Turn mode: the capability chats with its delegation; one `llm:chat` allow row attributed
/// user-via-capability; fake-llm saw the turn's two LLM calls plus exactly ONE chat call carrying the
/// broker-stamped key and no delegation.
#[test]
fn a_capability_chats_through_the_gateway_in_turn_mode() -> Result<()> {
    CHAT.configured()?;
    echo_ready()?;
    let before = llm_calls()?;
    let turn = drive_chat_turn(
        "chat-pos",
        &["capability:echo", "llm:chat"],
        CHAT.uses_flag,
        r#"CALL_TOOL:echo__chat:{"prompt":"ping"}"#,
    )?;
    assert!(
        turn.text
            .contains("chat reply from fake-chat-1: fake chat reply to: ping"),
        "the capability's chat result must come back through the turn: {:?} (HTTP {}, SSE body: {})",
        turn.text,
        turn.status,
        turn.body
    );
    assert_audit_rows(
        &turn,
        "llm:chat",
        "allow",
        "capability:echo",
        1,
        "exactly one chat decision, attributed user-via-capability",
    )?;
    let delta = calls_since(before)?;
    assert_eq!(
        calls_to(&delta, "/v1/messages").len(),
        2,
        "the turn's own two LLM calls: {delta:#?}"
    );
    let chat = calls_to(&delta, "/v1/chat/completions");
    assert_eq!(chat.len(), 1, "exactly ONE chat call: {delta:#?}");
    assert!(
        any_header_value_contains(chat[0], FAKE_ANTHROPIC_KEY),
        "broker-stamped key: {:#?}",
        chat[0]
    );
    assert!(
        !has_header(chat[0], "x-kubeclaw-delegation"),
        "no delegation header upstream: {:#?}",
        chat[0]
    );
    assert!(
        !any_header_value_contains(chat[0], "eyJ"),
        "no delegation token in any header value: {:#?}",
        chat[0]
    );
    assert!(
        !has_header(chat[0], "anthropic-version"),
        "chat never sends anthropic-version: {:#?}",
        chat[0]
    );
    Ok(())
}

/// Service mode: a minted token, no turn. One JSON call (usage present), then two streamed calls:
/// with `include_usage` the body carries the usage chunk, without it it does not; both end in `[DONE]`.
#[test]
fn a_service_token_chats_through_the_gateway_without_a_turn() -> Result<()> {
    let GatewayService { token, svc, .. } = &chat_service("chat-bg")?;
    assert!(
        token.starts_with("eyJ"),
        "premise of the `eyJ` scans: a minted delegation is a JWT"
    );
    let hdr = [("x-kubeclaw-delegation", token.as_str())];
    let audit_before = audit_high_water()?;
    let before = llm_calls()?;
    let (status, v, _) = gateway_post_json(
        "/v1/chat/completions",
        &hdr,
        &chat_request("hello", false, false),
    )?;
    assert_eq!(status, 200, "{v}");
    assert_eq!(
        v["choices"][0]["message"]["content"], "fake chat reply to: hello",
        "{v}"
    );
    assert!(
        v["usage"]["total_tokens"].as_u64().is_some_and(|n| n > 0),
        "usage passes through: {v}"
    );
    let streamed = |include_usage: bool| -> Result<String> {
        let (status, raw, h) = gateway_post_raw(
            "/v1/chat/completions",
            &hdr,
            &chat_request("hello again", true, include_usage),
        )?;
        assert_eq!(status, 200, "{raw}");
        assert!(
            h.get("content-type")
                .is_some_and(|c| c.to_str().unwrap_or("").starts_with("text/event-stream")),
            "an SSE content type passes through: {h:?}"
        );
        assert!(
            raw.ends_with("data: [DONE]\n\n"),
            "the sentinel is the last event: {raw:?}"
        );
        Ok(raw)
    };
    let with_usage = streamed(true)?;
    assert!(
        with_usage.contains("\"completion_tokens\""),
        "the usage chunk arrives when asked: {with_usage:?}"
    );
    let without = streamed(false)?;
    assert!(
        !without.contains("\"completion_tokens\""),
        "positive control: no usage chunk unless the caller asked (the gateway never injects it): {without:?}"
    );
    let delta = calls_since(before)?;
    assert_eq!(
        calls_to(&delta, "/v1/messages").len(),
        0,
        "no turn is involved: {delta:#?}"
    );
    let chat = calls_to(&delta, "/v1/chat/completions");
    assert_eq!(
        chat.len(),
        3,
        "one JSON call and two streamed calls: {delta:#?}"
    );
    for c in &chat {
        assert!(
            any_header_value_contains(c, FAKE_ANTHROPIC_KEY),
            "broker-stamped key: {c:#?}"
        );
        assert!(
            !any_header_value_contains(c, token),
            "the caller's token must never reach the upstream: {c:#?}"
        );
    }
    assert_eq!(
        audit_rows_since(
            audit_before,
            svc,
            "llm:chat",
            "allow",
            "capability:summarise"
        )?,
        3,
        "three service-mode decisions attributed svc:summarise via capability:summarise"
    );
    Ok(())
}

/// A user without `llm:chat` is refused and the upstream is never called, EVEN with `llm:messages`
/// and `llm:embeddings` granted (the grants are independent); control: grant it.
#[test]
fn chat_is_refused_when_not_granted_and_the_upstream_is_never_called() -> Result<()> {
    CHAT.configured()?;
    echo_ready()?;
    let before = llm_calls()?;
    let denied = drive_chat_turn(
        "chat-deny",
        &["capability:echo", "llm:messages", "llm:embeddings"],
        CHAT.uses_flag,
        r#"CALL_TOOL:echo__chat:{"prompt":"hello"}"#,
    )?;
    assert!(
        denied.text.contains("not_permitted"),
        "{:?} (SSE body: {})",
        denied.text,
        denied.body
    );
    assert_audit_rows(
        &denied,
        "llm:chat",
        "deny",
        "capability:echo",
        1,
        "one audit row",
    )?;
    let delta = calls_since(before)?;
    assert_eq!(
        calls_to(&delta, "/v1/chat/completions").len(),
        0,
        "the upstream must never see a refused chat call: {delta:#?}"
    );
    let before2 = llm_calls()?;
    let allowed = drive_chat_turn(
        "chat-allow",
        &["capability:echo", "llm:chat"],
        CHAT.uses_flag,
        r#"CALL_TOOL:echo__chat:{"prompt":"hello"}"#,
    )?;
    assert!(
        allowed.text.contains("chat reply from fake-chat-1"),
        "{:?} (SSE body: {})",
        allowed.text,
        allowed.body
    );
    assert_eq!(
        calls_to(&calls_since(before2)?, "/v1/chat/completions").len(),
        1,
        "positive control"
    );
    Ok(())
}

/// A capability that declares only `llm` (so a delegation IS minted) is refused `not_declared` even
/// though the user holds the grant; control: declaring `chat` works.
#[test]
fn chat_is_refused_not_declared_when_the_capability_omits_uses_chat() -> Result<()> {
    CHAT.configured()?;
    echo_ready()?;
    let grants = ["capability:echo", "llm:chat"];
    let before = llm_calls()?;
    let undeclared = drive_chat_turn(
        "chat-undecl",
        &grants,
        USES_ECHO_LLM_ONLY,
        r#"CALL_TOOL:echo__chat:{"prompt":"hello"}"#,
    )?;
    assert!(
        undeclared.text.contains("403") && undeclared.text.contains("not_declared"),
        "{:?} (SSE body: {})",
        undeclared.text,
        undeclared.body
    );
    assert_audit_rows(
        &undeclared,
        "llm:chat",
        "deny",
        "capability:echo",
        1,
        "one audit row",
    )?;
    assert_eq!(
        calls_to(&calls_since(before)?, "/v1/chat/completions").len(),
        0,
        "the upstream must never see an undeclared chat call"
    );
    let before2 = llm_calls()?;
    let ctl = drive_chat_turn(
        "chat-undecl-ctl",
        &grants,
        CHAT.uses_flag,
        r#"CALL_TOOL:echo__chat:{"prompt":"hello"}"#,
    )?;
    assert!(
        ctl.text.contains("chat reply from fake-chat-1"),
        "control turn must succeed: {:?} (SSE body: {})",
        ctl.text,
        ctl.body
    );
    assert_eq!(
        calls_to(&calls_since(before2)?, "/v1/chat/completions").len(),
        1,
        "positive control"
    );
    Ok(())
}

/// R6: chat is charged `llm_call`, the bucket messages uses. At 0 chat is refused with `retry-after`
/// and `embedding_call` is untouched; a refill restores service. Positive control for the "untouched"
/// reading: an embeddings call by the SAME principal DOES lower `embedding_call`, so the measurement
/// can see a decrement.
#[test]
fn the_llm_call_quota_is_shared_by_chat_for_a_service_principal() -> Result<()> {
    let GatewayService { token, svc, .. } = &gateway_service_with(
        &[&CHAT, &EMBEDDINGS],
        "chat-quota",
        json!({"chat": true, "embeddings": true}),
        "comp-svc-chat-emb",
        &["llm:chat", "llm:embeddings"],
    )?;
    let hdr = [("x-kubeclaw-delegation", token.as_str())];
    let emb_before = bucket_tokens(svc, "embedding_call")?;
    set_bucket_tokens(svc, "llm_call", "0")?;
    let (status, v, h) = gateway_post_json(
        "/v1/chat/completions",
        &hdr,
        &chat_request("x", false, false),
    )?;
    assert_eq!(status, 429, "{v}");
    assert_eq!(v["error"]["code"], "quota_exceeded", "{v}");
    assert!(
        h.get("retry-after").is_some(),
        "quota refusals carry retry-after: {h:?}"
    );
    assert_eq!(
        bucket_tokens(svc, "embedding_call")?,
        emb_before,
        "chat never touches embedding_call"
    );
    set_bucket_tokens(svc, "llm_call", "capacity")?;
    let (status, v, _) = gateway_post_json(
        "/v1/chat/completions",
        &hdr,
        &chat_request("x", false, false),
    )?;
    assert_eq!(status, 200, "positive control: refilled: {v}");
    assert!(
        bucket_tokens(svc, "llm_call")? < bucket_tokens_capacity(svc, "llm_call")?,
        "the successful chat call consumed from llm_call"
    );
    assert_eq!(
        bucket_tokens(svc, "embedding_call")?,
        emb_before,
        "a successful chat call still leaves embedding_call alone"
    );
    // positive control: the measurement sees a decrement when embedding_call IS charged
    let (status, v, _) = gateway_post_embeddings(&hdr, &embed_request())?;
    assert_eq!(status, 200, "{v}");
    assert!(
        bucket_tokens(svc, "embedding_call")? < emb_before,
        "an embeddings call lowers embedding_call (so 'unchanged' above is a real reading)"
    );
    Ok(())
}

// ---------- C2: gateway /mcp parity (schema check, unavailable callee, metrics) ----------

/// The service token of `svc:summarise` for the echo composition, plus its principal id and the audit high-water mark.
fn echo_service_token(admin: &Admin, tag: &str) -> Result<(String, String, i64)> {
    admin.prepare_echo_service()?;
    let token = admin.service_token("mint", tag)?;
    let svc = principal_uuid("svc:summarise")?;
    Ok((token, svc, audit_high_water()?))
}

/// Rows of `authz_audit` after `after_id` for `principal` whose reason is `reason`.
fn audit_reason_rows(after_id: i64, principal: &str, reason: &str) -> Result<i64> {
    Ok(psql_scalar(&format!(
        "SELECT count(*) FROM authz_audit WHERE id > {after_id} AND principal = '{principal}' AND reason = '{reason}'"
    ))?
    .parse()?)
}

/// The text of the first content block of an `isError` result.
fn result_text(v: &Value) -> String {
    v["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

/// A bad-arguments call through `/mcp` is refused with the callee's own schema message (a 200 isError result, as the turn path gives),
/// audited `invalid_arguments`, and capability-echo is never dialled for it. Control: valid arguments are dialled.
#[test]
fn nested_call_with_invalid_arguments_is_refused_with_the_schema_message() -> Result<()> {
    summarise_ready()?;
    echo_ready()?;
    let admin = Admin::start("mcp-badargs")?;
    let _restore = RestoreSummarise(&admin);
    let (token, svc, hw) = echo_service_token(&admin, "mcp-badargs")?;
    let watch = EchoWatch::start(Some(&svc))?;
    let call = |args: Value| {
        mcp_post(
            &token,
            "tools/call",
            json!({"name": "echo__echo", "arguments": args}),
        )
    };

    // echo's schema: {"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}.
    let (s, v) = call(json!({"text": 42}))?;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["result"]["isError"], true, "{v}");
    let msg = result_text(&v);
    assert!(
        msg.starts_with("arguments for tool ") && msg.contains("do not match its input schema"),
        "the isError text is the schema-check message naming the tool or the field: {v}"
    );
    let (s, v2) = call(json!({}))?;
    assert_eq!(s, 200, "{v2}");
    assert_eq!(v2["result"]["isError"], true, "{v2}");
    assert_eq!(
        watch.delta(&svc)?,
        0,
        "capability-echo must NOT be dialled for a call whose arguments violate its schema"
    );
    // Gateway gaps D9: refusal audit rows are rate-limited to one per (code, via, principal, resource) per 60 s, so the two
    // identical refusals write at most one new row, and a rerun within a minute may write none (the earlier row covers it).
    // So: at most one new row, and at least one `invalid_arguments` row for this key in the last ~65 s.
    assert!(
        audit_reason_rows(hw, &svc, "invalid_arguments")? <= 1,
        "the repeated refusal is rate-limited to one audit row per minute"
    );
    let recent: i64 = psql_scalar(&format!(
        "SELECT count(*) FROM authz_audit WHERE principal = '{svc}' AND reason = 'invalid_arguments' \
         AND created_at > now() - interval '65 seconds'"
    ))?
    .parse()?;
    assert!(
        recent >= 1,
        "the refusal is audited `invalid_arguments` (one row per key per minute)"
    );

    let (s, v) = call(json!({"text": "schema control"}))?;
    assert_eq!(s, 200, "{v}");
    assert_eq!(
        v["result"]["isError"], false,
        "control: valid arguments go through: {v}"
    );
    assert!(
        watch.delta(&svc)? >= 1,
        "control: capability-echo was dialled for the valid call"
    );
    Ok(())
}

/// C5: capability-echo's `structured_echo` returns `structuredContent` ONLY (an empty `content` array) and lists an `outputSchema`. The
/// turn path appends the compact JSON as one text block, so fake-llm (which echoes the tool result it received) shows the model got
/// `{"echo":"model-sees-me"}` and not an empty result.
#[test]
fn model_receives_structured_result_as_text() -> Result<()> {
    echo_ready()?;
    let turn = drive_turn_with(
        "structured-model",
        &["capability:echo"],
        &[("echo", ECHO_ENDPOINT, &[])],
        &[],
        r#"CALL_TOOL:echo__structured_echo:{"value":"model-sees-me"}"#,
    )?;
    assert!(
        turn.text.contains(r#"{"echo":"model-sees-me"}"#),
        "the model must see the structured result rendered as compact-JSON text: {:?}",
        turn.text
    );
    Ok(())
}

/// C5: a nested `tools/call` through the gateway `/mcp` forwards `structuredContent` to the calling capability, and `tools/list` carries
/// `title`, `outputSchema` and `annotations`. A result that violates the listed `outputSchema` is the fixed isError with no
/// `structuredContent`.
#[test]
fn nested_call_returns_structured_content_to_the_caller() -> Result<()> {
    summarise_ready()?;
    echo_ready()?;
    let admin = Admin::start("mcp-structured")?;
    let _restore = RestoreSummarise(&admin);
    let (token, _svc, _hw) = echo_service_token(&admin, "mcp-structured")?;

    let (s, v) = mcp_post(&token, "tools/list", json!({}))?;
    assert_eq!(s, 200, "{v}");
    let listed = v["result"]["tools"]
        .as_array()
        .and_then(|t| t.iter().find(|t| t["name"] == "echo__structured_echo"))
        .unwrap_or_else(|| panic!("echo__structured_echo is listed: {v}"));
    assert_eq!(listed["title"], "Structured echo", "{listed}");
    assert_eq!(listed["outputSchema"]["required"], json!(["echo"]), "{listed}");
    assert_eq!(listed["annotations"]["readOnlyHint"], true, "{listed}");

    let (s, v) = mcp_post(
        &token,
        "tools/call",
        json!({"name": "echo__structured_echo", "arguments": {"value": "nested"}}),
    )?;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["result"]["isError"], false, "{v}");
    assert_eq!(
        v["result"]["structuredContent"],
        json!({"echo": "nested"}),
        "the caller receives the structured content: {v}"
    );

    let (s, v) = mcp_post(
        &token,
        "tools/call",
        json!({"name": "echo__structured_echo", "arguments": {"value": "x", "bad": true}}),
    )?;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["result"]["isError"], true, "{v}");
    assert_eq!(
        result_text(&v),
        "tool returned structured content that does not match its output schema",
        "{v}"
    );
    assert!(
        v["result"].get("structuredContent").is_none(),
        "a mismatching structuredContent is dropped: {v}"
    );
    Ok(())
}

/// Deletes a tool output rule on drop (pass or fail), so a failed test leaves no rule behind.
struct OutputRuleGuard<'a>(&'a Admin, &'static str);

impl Drop for OutputRuleGuard<'_> {
    fn drop(&mut self) {
        if let Err(e) = self.0.cli(&["tool-output-rule", "delete", self.1]) {
            eprintln!("OutputRuleGuard: deleting rule {} failed: {e:#}", self.1);
        }
    }
}

/// PUTs a narrow rule (literal `nested-secret`, limited to the callee tool) and returns its cleanup guard. `apply_to_nested` is only
/// sent when `Some`, so the omitted-field default is exercised too.
fn put_echo_rule<'a>(
    admin: &'a Admin,
    name: &'static str,
    action: &str,
    apply_to_nested: Option<bool>,
) -> Result<OutputRuleGuard<'a>> {
    let mut body = json!({
        "name": name,
        "matcher": {"kind": "literal", "value": "nested-secret"},
        "action": action,
        "tools": ["echo__structured_echo"],
    });
    if let Some(flag) = apply_to_nested {
        body["apply_to_nested"] = json!(flag);
    }
    let guard = OutputRuleGuard(admin, name);
    let file = write_file(name, &body.to_string());
    admin.cli(&[
        "tool-output-rule",
        "put",
        "--file",
        file.0.to_str().unwrap(),
    ])?;
    Ok(guard)
}

/// Best-effort delete of both C6 rule names, so a rule a SIGKILLed run left behind cannot skew the test.
fn clear_c6_rules(admin: &Admin) {
    for name in [
        "c6-nested-withhold",
        "c6-nested-unflagged",
        "c6-nested-redact",
    ] {
        let _ = admin.cli(&["tool-output-rule", "delete", name]);
    }
}

/// A call to `echo__structured_echo` whose structured result carries the literal the rules match.
fn nested_secret_call(token: &str) -> Result<Value> {
    let (s, v) = mcp_post(
        token,
        "tools/call",
        json!({"name": "echo__structured_echo", "arguments": {"value": "has nested-secret inside"}}),
    )?;
    assert_eq!(s, 200, "{v}");
    Ok(v)
}

/// C6: a `withhold` rule flagged `apply_to_nested` replaces a callee's nested result with the fixed withhold text, drops its
/// `structuredContent`, and never names the rule. Control: an unmatched value still passes.
#[test]
fn nested_withhold_rule_hides_a_callee_result_from_the_caller() -> Result<()> {
    summarise_ready()?;
    echo_ready()?;
    let admin = Admin::start("mcp-nested-withhold")?;
    clear_c6_rules(&admin);
    let _restore = RestoreSummarise(&admin);
    let (token, _svc, _hw) = echo_service_token(&admin, "mcp-nested-withhold")?;
    let _rule = put_echo_rule(&admin, "c6-nested-withhold", "withhold", Some(true))?;

    // A write reaches every replica within seconds: poll until the withhold shows.
    let v = wait_until(
        "the nested withhold",
        Duration::from_secs(30),
        Duration::from_secs(1),
        || {
            let v = nested_secret_call(&token)?;
            Ok((v["result"]["isError"] == true).then_some(v))
        },
        || "the call stayed unfiltered".to_string(),
    )?;
    assert_eq!(result_text(&v), "tool output withheld", "{v}");
    assert!(
        v["result"].get("structuredContent").is_none(),
        "a withheld result keeps no structuredContent: {v}"
    );
    assert!(
        !v.to_string().contains("nested-secret") && !v.to_string().contains("c6-nested-withhold"),
        "neither the match nor the rule name reaches the caller: {v}"
    );
    assert_eq!(
        v["result"]["_meta"]["kubeclaw/filtered"], true,
        "a withheld nested result is marked filtered: {v}"
    );

    let (s, v) = mcp_post(
        &token,
        "tools/call",
        json!({"name": "echo__structured_echo", "arguments": {"value": "plain"}}),
    )?;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["result"]["isError"], false, "{v}");
    assert_eq!(v["result"]["structuredContent"], json!({"echo": "plain"}), "{v}");
    Ok(())
}

/// C6: a `withhold` rule without `apply_to_nested` never touches a nested result; setting the flag on the same rule then does (so the
/// earlier absence was the flag, not a rule that had not propagated).
#[test]
fn rule_without_the_flag_does_not_until_the_flag_is_set() -> Result<()> {
    summarise_ready()?;
    echo_ready()?;
    let admin = Admin::start("mcp-nested-unflagged")?;
    clear_c6_rules(&admin);
    let _restore = RestoreSummarise(&admin);
    let (token, _svc, _hw) = echo_service_token(&admin, "mcp-nested-unflagged")?;
    let _rule = put_echo_rule(&admin, "c6-nested-unflagged", "withhold", None)?;
    let got = admin.cli(&["tool-output-rule", "get", "c6-nested-unflagged"])?;
    let got: Value = serde_json::from_str(&got).with_context(|| format!("rule get: {got}"))?;
    assert_eq!(got["apply_to_nested"], false, "{got}");

    // Give the rule time to reach every replica before asserting its absence, then probe repeatedly.
    std::thread::sleep(Duration::from_secs(8));
    for _ in 0..3 {
        let v = nested_secret_call(&token)?;
        assert_eq!(v["result"]["isError"], false, "{v}");
        assert_eq!(
            v["result"]["structuredContent"],
            json!({"echo": "has nested-secret inside"}),
            "an unflagged rule leaves the nested result alone: {v}"
        );
        assert!(
            v["result"].get("_meta").is_none(),
            "an untouched nested result carries no filtered mark: {v}"
        );
        std::thread::sleep(Duration::from_secs(1));
    }

    // The same rule, now flagged (an upsert; its guard above still deletes it): the nested result is withheld.
    std::mem::forget(put_echo_rule(&admin, "c6-nested-unflagged", "withhold", Some(true))?);
    let v = wait_until(
        "the nested withhold after the flag is set",
        Duration::from_secs(30),
        Duration::from_secs(1),
        || {
            let v = nested_secret_call(&token)?;
            Ok((v["result"]["isError"] == true).then_some(v))
        },
        || "the call stayed unfiltered".to_string(),
    )?;
    assert_eq!(result_text(&v), "tool output withheld", "{v}");
    assert!(
        v["result"].get("structuredContent").is_none(),
        "a withheld result keeps no structuredContent: {v}"
    );
    assert_eq!(
        v["result"]["_meta"]["kubeclaw/filtered"], true,
        "once the rule applies, the result is marked filtered: {v}"
    );
    Ok(())
}

/// A `redact` rule flagged `apply_to_nested` rewrites the matched text in both the content block and `structuredContent`, and the
/// result is marked `_meta["kubeclaw/filtered"]` without naming the rule. Control: the unmatched call carries no mark.
#[test]
fn nested_redact_rule_marks_the_result_filtered() -> Result<()> {
    summarise_ready()?;
    echo_ready()?;
    let admin = Admin::start("mcp-nested-redact")?;
    clear_c6_rules(&admin);
    let _restore = RestoreSummarise(&admin);
    let (token, _svc, _hw) = echo_service_token(&admin, "mcp-nested-redact")?;
    let _rule = put_echo_rule(&admin, "c6-nested-redact", "redact", Some(true))?;

    let v = wait_until(
        "the nested redaction",
        Duration::from_secs(30),
        Duration::from_secs(1),
        || {
            let v = nested_secret_call(&token)?;
            let redacted = v["result"]["structuredContent"]["echo"]
                .as_str()
                .is_some_and(|t| t.contains("[redacted]"));
            Ok(redacted.then_some(v))
        },
        || "the call stayed unredacted".to_string(),
    )?;
    assert_eq!(
        v["result"]["content"],
        json!([]),
        "the echo returns its value only in structuredContent: {v}"
    );
    assert_eq!(
        v["result"]["structuredContent"],
        json!({"echo": "has [redacted] inside"}),
        "{v}"
    );
    assert_eq!(
        v["result"]["_meta"],
        json!({"kubeclaw/filtered": true}),
        "{v}"
    );
    assert!(
        !v.to_string().contains("nested-secret") && !v.to_string().contains("c6-nested-redact"),
        "neither the match nor the rule name reaches the caller: {v}"
    );

    let (s, v) = mcp_post(
        &token,
        "tools/call",
        json!({"name": "echo__structured_echo", "arguments": {"value": "plain"}}),
    )?;
    assert_eq!(s, 200, "{v}");
    assert_eq!(
        v["result"]["structuredContent"],
        json!({"echo": "plain"}),
        "{v}"
    );
    assert!(
        v["result"].get("_meta").is_none(),
        "an unmatched result carries no filtered mark: {v}"
    );
    Ok(())
}

/// Restores capability-echo on drop (pass or fail) and waits until its health is `healthy` again, so later tests are unaffected.
struct EchoScaledDown<'a>(&'a Admin);

impl EchoScaledDown<'_> {
    fn health(admin: &Admin) -> Result<String> {
        let out = admin.cli(&["registry", "get", "capability", "--name", "echo"])?;
        let v: Value = serde_json::from_str(&out)
            .with_context(|| format!("registry get capability: {out}"))?;
        Ok(v["health"]["status"]
            .as_str()
            .unwrap_or_default()
            .to_string())
    }
}

impl Drop for EchoScaledDown<'_> {
    fn drop(&mut self) {
        if let Err(e) = kubectl(&[
            "-n",
            NAMESPACE,
            "scale",
            "deployment/capability-echo",
            "--replicas=1",
        ]) {
            eprintln!("EchoScaledDown: scaling capability-echo back to 1 failed: {e:#}");
        }
        if wait_for_deployment("capability-echo", Duration::from_secs(180)) != RolloutOutcome::Ready
        {
            eprintln!("EchoScaledDown: capability-echo did not become Ready again");
        }
        let admin = self.0;
        let r = wait_until(
            "capability echo health `healthy` again",
            Duration::from_secs(120),
            Duration::from_secs(2),
            || Ok((Self::health(admin)? == "healthy").then_some(())),
            || format!("{:?}", Self::health(admin)),
        );
        if let Err(e) = r {
            eprintln!("EchoScaledDown: health did not return to `healthy`: {e:#}");
        }
    }
}

/// With capability-echo scaled to zero and its health `unreachable`, a call through `/mcp` is a 200 isError `capability unavailable`,
/// audited `capability_unavailable`; after restoring it the same call works.
#[test]
fn nested_call_to_a_down_capability_is_refused_capability_unavailable() -> Result<()> {
    summarise_ready()?;
    echo_ready()?;
    let admin = Admin::start("mcp-down")?;
    let _restore = RestoreSummarise(&admin);
    let (token, svc, hw) = echo_service_token(&admin, "mcp-down")?;
    let call = || {
        mcp_post(
            &token,
            "tools/call",
            json!({"name": "echo__echo", "arguments": {"text": "down probe"}}),
        )
    };
    let (s, v) = call()?;
    assert_eq!(s, 200, "control: echo is up: {v}");
    assert_eq!(v["result"]["isError"], false, "{v}");

    {
        let _restore_echo = EchoScaledDown(&admin);
        kubectl(&[
            "-n",
            NAMESPACE,
            "scale",
            "deployment/capability-echo",
            "--replicas=0",
        ])?;
        wait_until(
            "capability echo health `unreachable`",
            ticks::probe_ticks(4) + Duration::from_secs(60),
            ticks::SLOW_POLL,
            || Ok((EchoScaledDown::health(&admin)? == "unreachable").then_some(())),
            || format!("{:?}", EchoScaledDown::health(&admin)),
        )?;
        // The prober runs on the leader, and the health it writes reaches the other coordinators' breakers within about 5 s
        // (FOLLOWER_HEALTH_LAG). A call served by a follower in that window is still dialled and refused `could not verify the
        // tool definition`; only that answer is waited out. One replica: a single call.
        let v = settle_follower_health(
            "a call answered from the breaker (`capability unavailable`)",
            || {
                let (s, v) = call()?;
                assert_eq!(s, 200, "{v}");
                assert_eq!(v["result"]["isError"], true, "{v}");
                Ok(v)
            },
            |v| result_text(v) == "could not verify the tool definition",
        )?;
        assert_eq!(result_text(&v), "capability unavailable", "{v}");
        assert_eq!(
            audit_reason_rows(hw, &svc, "capability_unavailable")?,
            1,
            "audited `capability_unavailable`"
        );
    }

    // The way back has the same follower lag: a follower still on `unreachable` answers from its breaker until its reload.
    let v = settle_follower_health(
        "a call served after recovery",
        || {
            let (s, v) = call()?;
            assert_eq!(s, 200, "echo is back: {v}");
            Ok(v)
        },
        |v| v["result"]["isError"] == true && result_text(v) == "capability unavailable",
    )?;
    assert_eq!(v["result"]["isError"], false, "{v}");
    Ok(())
}

/// The value of the first sample of `series` (a metric name with its exact label set) in a Prometheus text body.
fn metric_sample(body: &str, series: &str) -> Option<f64> {
    body.lines()
        .find_map(|l| l.strip_prefix(series).and_then(|r| r.strip_prefix(' ')))
        .and_then(|v| v.trim().parse().ok())
}

/// Scrapes EVERY running coordinator pod's metrics listener (9004) through a port-forward per pod (the NetworkPolicy gates pod-to-pod
/// scrapes, not the forward). The counters are per process: on the HA profile a call is served by any of three replicas, so a
/// counter's value is the sum over the pods.
fn scrape_all_coordinator_metrics() -> Result<Vec<String>> {
    let pods = kubectl(&[
        "-n",
        NAMESPACE,
        "get",
        "pods",
        "-l",
        "app=coordinator",
        "--field-selector=status.phase=Running",
        "-o",
        "jsonpath={range .items[*]}{.metadata.name}{\"|\"}{.metadata.deletionTimestamp}{\"\\n\"}{end}",
    ])?;
    let names: Vec<&str> = pods
        .lines()
        .filter_map(|l| l.split_once('|'))
        .filter(|(n, deleting)| !n.is_empty() && deleting.is_empty())
        .map(|(n, _)| n)
        .collect();
    ensure!(!names.is_empty(), "no running coordinator pod to scrape");
    names
        .iter()
        .map(|n| scrape_coordinator_metrics(&format!("pod/{n}")))
        .collect()
}

/// The sum of `series` over the scraped bodies (a body without it counts 0).
fn metric_sum(bodies: &[String], series: &str) -> f64 {
    bodies.iter().filter_map(|b| metric_sample(b, series)).sum()
}

/// Scrapes one coordinator target's metrics listener (9004) through a port-forward.
fn scrape_coordinator_metrics(target: &str) -> Result<String> {
    let pf = PortForward::start_target(NAMESPACE, target, 9004)?;
    let resp = reqwest::blocking::Client::new()
        .get(format!("http://127.0.0.1:{}/metrics", pf.local_port))
        .timeout(Duration::from_secs(15))
        .send()
        .context("GET the coordinator /metrics")?;
    ensure!(
        resp.status().is_success(),
        "coordinator /metrics answered {}",
        resp.status()
    );
    Ok(resp.text()?)
}

/// A successful nested call increases `kubeclaw_gateway_tool_calls_total{capability="echo",outcome="ok"}`, and the request counter and
/// in-flight gauge are exported.
#[test]
fn gateway_metrics_count_nested_calls() -> Result<()> {
    summarise_ready()?;
    echo_ready()?;
    let admin = Admin::start("mcp-metrics")?;
    let _restore = RestoreSummarise(&admin);
    let (token, _svc, _hw) = echo_service_token(&admin, "mcp-metrics")?;
    let calls = r#"kubeclaw_gateway_tool_calls_total{capability="echo",outcome="ok"}"#;
    let before = metric_sum(&scrape_all_coordinator_metrics()?, calls);
    for i in 0..2 {
        let (s, v) = mcp_post(
            &token,
            "tools/call",
            json!({"name": "echo__echo", "arguments": {"text": format!("metrics {i}")}}),
        )?;
        assert_eq!(s, 200, "{v}");
        assert_eq!(v["result"]["isError"], false, "{v}");
    }
    // The counter is recorded when the handler finishes: retry the scrape within a bounded deadline until the delta shows.
    let deadline = Instant::now() + Duration::from_secs(20);
    let (bodies, after) = loop {
        let bodies = scrape_all_coordinator_metrics()?;
        let after = metric_sum(&bodies, calls);
        if after >= before + 2.0 || Instant::now() >= deadline {
            break (bodies, after);
        }
        std::thread::sleep(Duration::from_secs(1));
    };
    let body = bodies.join("\n");
    assert!(
        after >= before + 2.0,
        "`{calls}` went {before} -> {after}, expected at least +2: {body}"
    );
    let requests = body.lines().any(|l| {
        l.starts_with("kubeclaw_gateway_requests_total{")
            && l.contains(r#"route="mcp""#)
            && l.contains(r#"outcome="ok""#)
    });
    assert!(
        requests,
        "kubeclaw_gateway_requests_total{{route=\"mcp\",outcome=\"ok\"}} is exported: {body}"
    );
    for pool in ["pre_auth", "llm", "mcp", "mcp_nested", "other"] {
        let series = format!(r#"kubeclaw_gateway_in_flight{{pool="{pool}"}}"#);
        assert!(metric_sample(&body, &series).is_some(), "{series} is exported: {body}");
    }
    Ok(())
}

// ---------- C3: run and API-key scope on nested /mcp calls ----------

const SCOPE_PROFILE: &str = "comp_scope_run";
const OUTER_TOOL: &str = "summarise__summarise_via_echo";
const RUN_SCOPE_ENV: &str = "KUBECLAW_GATEWAY_RUN_SCOPE";

/// Removes the e2e profile (and its runs, which cascade from the conversation) even when the test fails.
struct ScopeProfileGuard;

impl Drop for ScopeProfileGuard {
    fn drop(&mut self) {
        if let Err(e) = psql_scalar(&format!(
            "DELETE FROM agent_profile WHERE name = '{SCOPE_PROFILE}'"
        )) {
            eprintln!("capability_composition: could not delete profile {SCOPE_PROFILE}: {e:#}");
        }
    }
}

/// A turn whose model starts a subagent run of `SCOPE_PROFILE` (selecting `tools`); the run calls
/// `summarise_via_echo`, which calls `echo` through `/mcp` inside the run's delegation. Returns the
/// turn (its text carries the run's report) and the echo watch snapshotted before it.
fn scoped_run_turn(
    admin: &Admin,
    tag: &str,
    tools: &[&str],
) -> Result<(Turn, EchoWatch, ScopeProfileGuard)> {
    echo_ready()?;
    let guard = ScopeProfileGuard;
    let file = write_file(
        &format!("scope-profile-{tag}"),
        &json!({
            "description": "e2e run-scope profile",
            "system_prompt": "Complete the task you are given, then reply with a concise report.",
            "tools": tools,
            "modes": "both",
        })
        .to_string(),
    );
    let stored = admin.cli(&["agent-profile", "put", SCOPE_PROFILE, "--file", file.to_str().unwrap()])?;
    let stored: Value = serde_json::from_str(&stored).context("agent-profile put output")?;
    ensure!(stored["name"] == SCOPE_PROFILE, "stored profile: {stored}");
    let watch = EchoWatch::start(None)?;
    let task = format!(r#"CALL_TOOL:{OUTER_TOOL}:{}"#, json!({"text": "relay me"}));
    let grants = [
        "capability:summarise",
        "capability:echo",
        "llm:messages",
        "tool:kubeclaw/run_agent",
        &format!("agent:{SCOPE_PROFILE}"),
    ];
    let turn = drive_turn_with(
        tag,
        &grants,
        &[("summarise", SUMMARISE_ENDPOINT, &[]), ("echo", ECHO_ENDPOINT, &[])],
        &["--capability-uses", USES_ECHO],
        &format!(
            "CALL_TOOL:kubeclaw/run_agent:{}",
            json!({"profile": SCOPE_PROFILE, "task": task})
        ),
    )?;
    Ok((turn, watch, guard))
}

/// Fails loudly unless the coordinator enforces the run scope (the env var unset or `enforce`): a leaked `audit` (a failed restore of
/// an earlier test) would make the refusal tests fail confusingly and the success tests pass vacuously.
fn require_enforce_run_scope() -> Result<()> {
    let live = live_coordinator_env(RUN_SCOPE_ENV)?;
    anyhow::ensure!(
        live.is_empty() || live == "enforce",
        "{RUN_SCOPE_ENV}={live:?} on the coordinator: restore it (unset or enforce) before running the scope tests"
    );
    Ok(())
}

/// The run's profile selects the outer capability's tool only: the nested `echo` call is refused
/// 403 `outside_run_scope` (audited, deny), the callee is never dialled, and the report shows it.
/// Control: the same run with the nested capability selected is dialled (next test).
#[test]
fn narrowed_run_cannot_reach_a_nested_tool_outside_its_tools() -> Result<()> {
    require_enforce_run_scope()?;
    let admin = Admin::start("scope-n")?;
    let (turn, watch, _g) = scoped_run_turn(&admin, "scope-narrow", &[OUTER_TOOL])?;
    assert!(
        turn.text.contains("403") && turn.text.contains("outside_run_scope"),
        "the run's report must show the refusal: {:?}",
        turn.text
    );
    assert!(!turn.text.contains("verified principal"), "{:?}", turn.text);
    assert_eq!(
        audit_reason_rows(turn.audit_after_id, &turn.principal, "outside_run_scope")?,
        1,
        "exactly one outside_run_scope audit row"
    );
    assert!(audit_rows(&turn, "capability:echo", "deny", "capability:summarise")? >= 1);
    assert_eq!(watch.delta(&turn.principal)?, 0, "echo must not be dialled");
    Ok(())
}

/// Same run, but the profile also selects the nested capability's tools: the call goes through.
#[test]
fn the_same_run_succeeds_when_the_profile_selects_the_nested_capability() -> Result<()> {
    require_enforce_run_scope()?;
    let admin = Admin::start("scope-w")?;
    let (turn, watch, _g) =
        scoped_run_turn(&admin, "scope-wide", &[OUTER_TOOL, "echo__*"])?;
    assert!(
        turn.text.contains("relay me")
            && turn.text.contains(&format!("verified principal: {}", turn.principal)),
        "{:?}",
        turn.text
    );
    assert!(!turn.text.contains("outside_run_scope"), "{:?}", turn.text);
    assert_eq!(audit_reason_rows(turn.audit_after_id, &turn.principal, "outside_run_scope")?, 0);
    assert!(watch.delta(&turn.principal)? >= 1, "echo handled the nested call");
    // A `*` profile is not narrowed either.
    let (star, star_watch, _g2) = scoped_run_turn(&admin, "scope-star", &["*"])?;
    assert!(star.text.contains("relay me"), "{:?}", star.text);
    assert!(star_watch.delta(&star.principal)? >= 1);
    Ok(())
}

fn live_coordinator_env(name: &str) -> Result<String> {
    kubectl(&[
        "-n", NAMESPACE, "get", "deployment/coordinator", "-o",
        &format!("jsonpath={{.spec.template.spec.containers[0].env[?(@.name==\"{name}\")].value}}"),
    ])
    .map(|s| s.trim().to_string())
}

/// Sets (`Some`) or removes (`None`) a coordinator env var and rolls the Deployment, only when it differs.
fn set_coordinator_env(name: &str, value: Option<&str>) -> Result<()> {
    let live = live_coordinator_env(name)?;
    let arg = match value {
        Some(v) if live != v => format!("{name}={v}"),
        None if !live.is_empty() => format!("{name}-"),
        _ => return Ok(()),
    };
    kubectl(&["-n", NAMESPACE, "set", "env", "deployment/coordinator", &arg])
        .context("kubectl set env on the coordinator")?;
    restart_deployment_and_wait_stable("coordinator", "app=coordinator")
}

/// Restores the coordinator's run-scope env as it was, pass or fail.
struct RestoreRunScopeEnv {
    prior: String,
}

impl Drop for RestoreRunScopeEnv {
    fn drop(&mut self) {
        let prior = (!self.prior.is_empty()).then_some(self.prior.as_str());
        if let Err(e) = set_coordinator_env(RUN_SCOPE_ENV, prior) {
            eprintln!("capability_composition: FAILED to restore {RUN_SCOPE_ENV}={:?}: {e:#}", self.prior);
        }
    }
}

/// `KUBECLAW_GATEWAY_RUN_SCOPE=audit`: the narrowed run's nested call goes through (echo dialled),
/// with exactly one allow row `outside_run_scope_audit` and no refusal row.
#[test]
fn audit_mode_lets_the_nested_call_through() -> Result<()> {
    let _ = ring();
    require_enforce_run_scope()?;
    let _restore = RestoreRunScopeEnv { prior: live_coordinator_env(RUN_SCOPE_ENV)? };
    set_coordinator_env(RUN_SCOPE_ENV, Some("audit"))?;
    let admin = Admin::start("scope-a")?;
    let (turn, watch, _g) = scoped_run_turn(&admin, "scope-audit", &[OUTER_TOOL])?;
    assert!(
        turn.text.contains("relay me") && !turn.text.contains("outside_run_scope"),
        "audit mode lets the call through: {:?}",
        turn.text
    );
    assert!(watch.delta(&turn.principal)? >= 1, "echo handled the nested call");
    assert_eq!(
        audit_reason_rows(turn.audit_after_id, &turn.principal, "outside_run_scope_audit")?,
        1
    );
    assert_eq!(audit_reason_rows(turn.audit_after_id, &turn.principal, "outside_run_scope")?, 0);
    let verdict = psql_scalar(&format!(
        "SELECT verdict FROM authz_audit WHERE id > {} AND principal = '{}' AND reason = 'outside_run_scope_audit'",
        turn.audit_after_id, turn.principal
    ))?;
    assert_eq!(verdict, "allow");
    Ok(())
}

// ---------- C4: gateway permit pools ----------

const PER_CALLER_MCP_ENV: &str = "KUBECLAW_GATEWAY_MAX_IN_FLIGHT_PER_CALLER_MCP";

/// Restores the coordinator's per-caller `mcp` cap as it was, pass or fail.
struct RestorePerCallerMcpCap {
    prior: String,
}

impl Drop for RestorePerCallerMcpCap {
    fn drop(&mut self) {
        let prior = (!self.prior.is_empty()).then_some(self.prior.as_str());
        if let Err(e) = set_coordinator_env(PER_CALLER_MCP_ENV, prior) {
            eprintln!("capability_composition: FAILED to restore {PER_CALLER_MCP_ENV}={:?}: {e:#}", self.prior);
        }
    }
}

/// Choice: the cap is set to 1 on the coordinator for the duration of this test only (the same
/// flip-and-restore as the run-scope audit test; the rest of the suite never runs concurrently
/// with it, `--test-threads=1`). One `via` (`capability:summarise`) holds its single `mcp`
/// permit with a long `echo__sleep`; a second `/mcp` call by the same `via` is refused 429
/// `concurrency_cap` and echo is not dialled for it. A different `via` is not
/// refused for the cap, and the same `via` still gets an LLM answer (separate pool). Once the
/// slow call ends the `via` is admitted again.
#[test]
fn per_caller_cap_returns_429_and_another_caller_still_succeeds() -> Result<()> {
    summarise_ready()?;
    echo_ready()?;
    let live = live_coordinator_env(PER_CALLER_MCP_ENV)?;
    ensure!(
        live.is_empty() || live == "8",
        "{PER_CALLER_MCP_ENV}={live:?} on the coordinator: restore it (unset or 8) before running this test"
    );
    let _restore = RestorePerCallerMcpCap { prior: live };
    set_coordinator_env(PER_CALLER_MCP_ENV, Some("1"))?;
    let admin = Admin::start("mcp-cap")?;
    let _restore_summarise = RestoreSummarise(&admin);
    admin.prepare_echo_service()?;
    let _ = admin.service_token("mint", "mcp-cap")?;
    let svc = principal_uuid("svc:summarise")?;
    let epoch: i32 = psql_scalar("SELECT token_epoch FROM \"user\" WHERE username = 'svc:summarise'")?.parse()?;
    let token_via = |via: &str| -> Result<String> {
        ring().mint_delegation(
            &kubeclaw_broker::DelegationClaims { tree: None, cid: None,
                sub: svc.clone(),
                via: via.into(),
                mode: kubeclaw_broker::DelegationMode::Service,
                turn_id: None,
                channel_instance: None,
                conversation_ref: None,
                depth: 1,
                epoch: Some(epoch),
                task_id: None,
                agent_run: None,
                guard_hops: None,
                scope: kubeclaw_broker::ScopeClaim::Unscoped,
            },
            Duration::from_secs(300),
        )
    };
    let token = token_via("capability:summarise")?;
    // The cap is per coordinator (INSTALL "Per-coordinator limits"): with several replicas the broker's Service spreads the two
    // calls over them, and a second call on another replica is rightly admitted. There both calls go to ONE pod's gateway
    // directly (a port-forward to its 9003, the same delegation header; the broker route is a passthrough and the NetworkPolicy
    // that confines 9003 to the broker does not apply to a port-forward). One replica keeps the broker route.
    let pinned = pinned_coordinator_pod()?;
    let sleep_call = |t: String, ms: u64, pod: Option<String>| {
        std::thread::spawn(move || {
            mcp_post_to(pod.as_deref(), &t, "tools/call", json!({"name": "echo__sleep", "arguments": {"ms": ms}}))
        })
    };
    let slow = sleep_call(token.clone(), 8000, pinned.clone());
    // Wait (bounded) until the first call holds its /mcp permit.
    let mcp_gauge = r#"kubeclaw_gateway_in_flight{pool="mcp"}"#;
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline
        && metric_sum(&scrape_all_coordinator_metrics()?, mcp_gauge) < 1.0
    {
        std::thread::sleep(Duration::from_millis(250));
    }

    // Second call by the same via while the first holds the only permit (on the same coordinator).
    let (pf, url) = mcp_route(pinned.as_deref())?;
    let resp = reqwest::blocking::Client::new()
        .post(format!("http://127.0.0.1:{}{url}", pf.local_port))
        .header("x-kubeclaw-delegation", &token)
        .json(&json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"echo__echo","arguments":{"text":"over the cap"}}}))
        .timeout(Duration::from_secs(30))
        .send()
        .context("second /mcp call")?;
    let status = resp.status().as_u16();
    let retry_after = resp
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let body: Value = resp.json().unwrap_or(Value::Null);
    assert_eq!(status, 429, "the via's second concurrent call is refused: {body}");
    assert!(body.to_string().contains("concurrency_cap"), "{body}");
    assert_eq!(retry_after.as_deref(), Some("1"), "the cap's 429 carries Retry-After: 1");

    // Another via is not refused for the cap (it is refused for authorisation: it declares no uses).
    let (s_other, v_other) = mcp_post(
        &token_via("capability:echo")?,
        "tools/call",
        json!({"name": "echo__echo", "arguments": {"text": "other caller"}}),
    )?;
    assert_ne!(s_other, 429, "a different via has its own sub-cap: {v_other}");

    // The same via still gets an LLM answer: llm is a separate pool.
    let (s_llm, v_llm) = gateway_post(&token)?;
    assert_eq!(s_llm, 200, "llm pool unaffected by the mcp sub-cap: {v_llm}");

    // The slow call finishes, then the via is admitted again.
    let (s_slow, v_slow) = slow.join().map_err(|_| anyhow::anyhow!("slow call thread panicked"))??;
    assert_eq!(s_slow, 200, "{v_slow}");
    let (s_again, v_again) = mcp_post(
        &token,
        "tools/call",
        json!({"name": "echo__echo", "arguments": {"text": "after release"}}),
    )?;
    assert_eq!(s_again, 200, "the permit was released: {v_again}");
    Ok(())
}

// ---------- C8: service-mode gateway /mcp tools/call runs on_tool_call guards ----------

const CALL_HOOK: &str = "kubeclaw.on_tool_call";

impl Admin {
    /// Registers `echo` declaring `hooks` with `hook_config` (a PUT is a full replace).
    fn put_echo(&self, hooks: Value, hook_config: Value) -> Result<()> {
        let dig = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let echo = write_file(
            "echo-manifest-c8",
            &json!({
                "name": "echo", "image": format!("ghcr.io/kubeclaw/echo@sha256:{dig}"),
                "endpoint": ECHO_ENDPOINT, "credentials": [], "hooks": hooks, "hook_config": hook_config
            })
            .to_string(),
        );
        self.cli(&["registry", "put", "capability", "--file", echo.to_str().unwrap()])
            .map(|_| ())
    }
}

/// On drop, puts `echo` back to what `prepare_echo_service` registers (no tool-call hook, no hook_config).
struct RestoreEchoHooks<'a>(&'a Admin);

impl Drop for RestoreEchoHooks<'_> {
    fn drop(&mut self) {
        if let Err(e) = self.0.put_echo(json!(["kubeclaw/on_turn_pre"]), json!({})) {
            eprintln!("RestoreEchoHooks: restoring echo's manifest failed: {e:#}");
        }
    }
}

/// On drop, disables `svc:echo` (a test that minted its token must not leave a live service principal for the next suite).
struct DisableSvcEcho<'a>(&'a Admin);

impl Drop for DisableSvcEcho<'_> {
    fn drop(&mut self) {
        if let Err(e) = self.0.cli_raw(&["user", "disable", "svc:echo"]) {
            eprintln!("DisableSvcEcho: disabling svc:echo failed: {e:#}");
        }
    }
}

/// C8: echo declares an `all`-scope `on_tool_call` guard. A service-token call (`svc:summarise`) to `echo__echo` is judged: the
/// deny-by-argument text is refused (isError `tool call refused by echo`, a `guard:echo` `call_denied` audit row; the refusal text and
/// the single deny row are asserted, not echo's tool being undialled); a plain text passes and echo's tool runs (control).
#[test]
fn a_service_token_call_is_denied_by_an_all_guard() -> Result<()> {
    summarise_ready()?;
    echo_ready()?;
    let admin = Admin::start("mcp-svc-guard")?;
    let _restore_summarise = RestoreSummarise(&admin);
    let (token, _svc, _hw) = echo_service_token(&admin, "mcp-svc-guard")?;
    let _restore_echo = RestoreEchoHooks(&admin);
    admin.put_echo(
        json!([CALL_HOOK]),
        json!({CALL_HOOK: {"scope": "all", "budget_secs": 10}}),
    )?;
    let call = |text: &str| {
        mcp_post(
            &token,
            "tools/call",
            json!({"name": "echo__echo", "arguments": {"text": text}}),
        )
    };
    let guard_rows = |hw: i64, reason: &str| -> Result<i64> {
        Ok(psql_scalar(&format!(
            "SELECT count(*) FROM authz_audit WHERE id > {hw} AND resource = 'guard:echo' AND reason = '{reason}'"
        ))?
        .parse()?)
    };

    // The manifest write reaches every replica within seconds: poll until the guard denies.
    let (v, hw) = {
        let mut last = Value::Null;
        let mut found = None;
        for _ in 0..30 {
            let hw = audit_high_water()?;
            let (s, v) = call("guard-call-deny")?;
            assert_eq!(s, 200, "{v}");
            if v["result"]["isError"] == true {
                found = Some((v, hw));
                break;
            }
            last = v;
            std::thread::sleep(Duration::from_secs(1));
        }
        found.unwrap_or_else(|| panic!("the all guard never denied the service call: {last}"))
    };
    assert!(
        result_text(&v).starts_with("tool call refused by echo"),
        "the guard's refusal reaches the calling capability: {v}"
    );
    assert_eq!(guard_rows(hw, "call_denied")?, 1, "one guard deny row: {v}");

    // control: a plain call is judged (guard dialled) and allowed, so echo's own tool runs.
    let (s, v) = call("plain service words")?;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["result"]["isError"], false, "a passing call goes through: {v}");
    assert!(
        result_text(&v).contains("plain service words (verified principal"),
        "echo ran: {v}"
    );
    Ok(())
}

/// C8: a capability that declares an `on_tool_call` hook (echo) calling `/mcp` with its OWN service token is refused 403
/// `guard_hops_required`; the same call by `svc:summarise` (no hook) is not.
#[test]
fn a_guard_own_token_call_is_refused_guard_hops_required() -> Result<()> {
    summarise_ready()?;
    echo_ready()?;
    let admin = Admin::start("mcp-hops-req")?;
    let _restore_summarise = RestoreSummarise(&admin);
    let (control_token, _svc, _hw) = echo_service_token(&admin, "mcp-hops-ctl")?;
    let _restore_echo = RestoreEchoHooks(&admin);
    admin.put_echo(
        json!([CALL_HOOK]),
        json!({CALL_HOOK: {"scope": "all", "budget_secs": 10}}),
    )?;
    let _disable_echo = DisableSvcEcho(&admin);
    // A previous run's DisableSvcEcho left svc:echo disabled, and mint refuses a disabled principal (409). `enable` is
    // idempotent and fails only when the principal does not exist yet (the mint then creates it), so its result is ignored.
    let _ = admin.cli_raw(&["user", "enable", "svc:echo"]);
    let own = admin.service_token_for("echo", "mint", "mcp-hops-req")?;
    let body = json!({"name": "echo__echo", "arguments": {"text": "x"}});

    let (s, v) = {
        let mut out = (0, Value::Null);
        for _ in 0..30 {
            out = mcp_post(&own, "tools/call", body.clone())?;
            if out.0 == 403 {
                break;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        out
    };
    assert_eq!(s, 403, "{v}");
    assert_eq!(v["type"], "error", "{v}");
    assert_eq!(v["error"]["type"], "permission_error", "{v}");
    assert_eq!(
        v["error"]["message"],
        "guard_hops_required: a capability that declares an on_tool_call or on_tool_result hook must call through the delegation it was handed, not its own token",
        "{v}"
    );

    // control: the caller without the hook is not refused for hops (it may be guarded, but the call reaches the guard phase).
    let (s, v) = mcp_post(&control_token, "tools/call", json!({"name": "echo__echo", "arguments": {"text": "plain"}}))?;
    assert_eq!(s, 200, "a caller without the hook is not refused guard_hops_required: {v}");
    Ok(())
}

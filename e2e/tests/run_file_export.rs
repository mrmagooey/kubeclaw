// e2e/tests/run_file_export.rs
//
// Run file export (docs/specs/2026-12-30-v2-run-file-export.md, the cluster cases of section 15): files a warm sandbox call leaves under
// /work/out move to the export bucket and are read by export id, never through the model. The bucket is the Garage single-node fixture of
// the e2e overlay (e2e/manifests/garage.yaml, bootstrapped by e2e/harness-lib.sh harness_garage_up; the exports component is on in
// e2e/manifests/kustomization.yaml). The test process plays the engine worker of `capability-echo` exactly as e2e/tests/task_workspaces.rs
// does (a model turn calls `echo__slow_task` to create the PARENT capability task, the worker starts background agent runs under it through
// the gateway with the `svc:echo` token); a run whose task text is `CALL_TOOL:kubeclaw/sandbox_exec:{...}` makes one sandbox call. Live
// chat turns call the sandbox tool directly the same way.
//
// Fixture: sandbox `box-export` (task scope, `network: none`, `approval: never`, `limits.work_mib` 600 so a 256 MiB file fits, allowlist
// sh/dd/head/rev/sha256sum: busybox applets of the fixture image; every command runs as `sh -c`) and `box-export-conv` (the same, scoped
// to the conversation, for live turns and a model's subagent run), the agent profile `e2e_export_box` (tools: exactly the sandbox tool),
// the echo capability's `uses` with `exports: true` (the retrieval token comes with the 202 of a run start), a second registered capability
// `rfe_other` (its own task row is copied from a real one, as e2e/tests/task_state.rs does, so it can mint a token of its own), three users
// with a channel each (the owner, a user whose data is erased, and through the admin CLI a second user with no exports), and three
// operators holding `read admin:exports`, `read` + `admin admin:exports`, or an unrelated admin permission. Every user and operator reads
// through an admin API key on the admin listener.
//
// Bucket object counts (`garage bucket info`) are bucket-wide: the tests serialize on a mutex and compare a count taken before with one
// taken after. Expiry and deletion wait for the export sweep (60 s ticks), so this file takes several minutes.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` (or cluster-refresh.sh) with images rebuilt from this branch (migration 0133, the
// coordinator, the executor, capability-echo's `slow_task`) and `--test-threads=1`.
mod support;

use std::io::Read;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use kubeclaw_capability_sdk::{AgentRuns, RunView, TaskDelegation};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use support::*;

static SERIAL: Mutex<()> = Mutex::new(());

const USER: &str = "rfe-user";
const CHANNEL: &str = "rfe-http";
/// A user whose data the operator erases (their own channel).
const GONE: &str = "rfe-gone";
const CHANNEL_GONE: &str = "rfe-gone-http";
/// A second user with no exports at all.
const USER_B: &str = "rfe-user-b";
const OP_READ: &str = "rfe-op-read";
const OP_ADMIN: &str = "rfe-op-admin";
const OP_NONE: &str = "rfe-op-none";
const ROLE_READ: &str = "rfe-exports-read";
const ROLE_ADMIN: &str = "rfe-exports-admin";
const ROLE_NONE: &str = "rfe-tasks-read";
const NATIVE_USER: &str = "e2e-user";
const ADMIN: &str = "rfe-admin";
const ADMIN_PW: &str = "rfe-admin-password-1";
const ECHO_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";
/// The second capability only needs a registry row and a service principal: nothing calls its endpoint.
const OTHER_CAPABILITY: &str = "rfe_other";
const OTHER_ENDPOINT: &str = "http://capability-summarise.kubeclaw-e2e.svc.cluster.local:8080/mcp";
const IMAGE: &str = "tool-sandbox-fixture:e2e";
const SANDBOX: &str = "box-export";
const SANDBOX_CONV: &str = "box-export-conv";
const PROFILE: &str = "e2e_export_box";
const TOOL: &str = "kubeclaw/sandbox_exec";
const EXT_PREFIX: &str = "rfe-";
const BUCKET: &str = "kubeclaw-exports";
const BIG: u64 = 268_435_456;
const DEFAULT_RETAIN_SECONDS: u64 = 259_200;
/// A run whose sandbox call starts a pod and may move 256 MiB.
const RUN_BUDGET: Duration = Duration::from_secs(600);
/// The export sweep runs every 60 s: two ticks plus slack.
const SWEEP_BUDGET: Duration = Duration::from_secs(180);
/// The model-visible text of a refused clear (crates/coordinator/src/turn/warm_out.rs).
const CLEAR_REFUSAL: &str = "the sandbox could not prepare /work/out";

/// Removes this suite's pods, rows, tasks, sandboxes, profile, conversations, keys and roles, pass or fail. Export rows are marked `erasing`
/// (not deleted), so the sweep also removes their objects from the bucket.
struct Cleanup;

impl Cleanup {
    fn sweep() {
        let _ = kubectl(&[
            "-n",
            NAMESPACE,
            "delete",
            "pods",
            "-l",
            "kubeclaw.io/warm=true",
            "--grace-period=0",
            "--force",
            "--wait=false",
            "--ignore-not-found",
        ]);
        let channels = format!("'{CHANNEL}', '{CHANNEL_GONE}'");
        let users =
            format!("'{USER}', '{GONE}', '{USER_B}', '{OP_READ}', '{OP_ADMIN}', '{OP_NONE}'");
        for sql in [
            format!("UPDATE run_export SET state = 'erasing', path = '[erased]' WHERE sandbox IN ('{SANDBOX}', '{SANDBOX_CONV}') AND state <> 'erasing'"),
            format!("UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'system:e2e-cleanup', cancel_reason = 'e2e' WHERE external_id LIKE '{EXT_PREFIX}%' AND status = 'running'"),
            format!("DELETE FROM warm_sandbox WHERE sandbox IN ('{SANDBOX}', '{SANDBOX_CONV}')"),
            format!("DELETE FROM warm_sandbox_scope WHERE sandbox IN ('{SANDBOX}', '{SANDBOX_CONV}')"),
            format!("DELETE FROM task WHERE source = 'agent' AND parent_task_id IN (SELECT id FROM task WHERE external_id LIKE '{EXT_PREFIX}%')"),
            format!("DELETE FROM task WHERE external_id LIKE '{EXT_PREFIX}%'"),
            format!("DELETE FROM conversation WHERE channel_instance_id IN ({channels})"),
            format!("DELETE FROM sandbox_manifest WHERE name IN ('{SANDBOX}', '{SANDBOX_CONV}')"),
            format!("DELETE FROM agent_profile WHERE name = '{PROFILE}'"),
            format!("DELETE FROM role WHERE name LIKE 'e2e-fixture-sandbox:{SANDBOX}%'"),
            format!("DELETE FROM role_permission WHERE verb = 'invoke' AND resource IN ('sandbox:{SANDBOX}', 'sandbox:{SANDBOX_CONV}')"),
            format!("DELETE FROM quota_bucket WHERE principal IN (SELECT id FROM \"user\" WHERE username IN ({users}))"),
            format!("DELETE FROM admin_api_key WHERE user_id IN (SELECT id FROM \"user\" WHERE username IN ({users}))"),
            format!("DELETE FROM capability_manifest WHERE name = '{OTHER_CAPABILITY}'"),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("run_file_export cleanup failed ({sql}): {e:#}");
            }
        }
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        Cleanup::sweep();
    }
}

/// A parent capability task, created through a normal chat turn.
struct Parent {
    ext: String,
    id: String,
}

/// One export as the note of a call reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Noted {
    path: String,
    size: u64,
    sha256: String,
    id: String,
}

/// The `[exported out/<path>: <size> bytes, sha256 <hex>, export <id>]` lines of a result text.
fn exported(text: &str) -> Vec<Noted> {
    let mut out = Vec::new();
    for part in text.split("[exported out/").skip(1) {
        let Some(end) = part.find(']') else { continue };
        let body = &part[..end];
        let Some((path, rest)) = body.rsplit_once(": ") else {
            continue;
        };
        let mut size = None;
        let (mut sha256, mut id) = (String::new(), String::new());
        for field in rest.split(", ") {
            if let Some(n) = field.strip_suffix(" bytes") {
                size = n.parse().ok();
            } else if let Some(h) = field.strip_prefix("sha256 ") {
                sha256 = h.to_string();
            } else if let Some(i) = field.strip_prefix("export ") {
                id = i.split(';').next().unwrap_or_default().trim().to_string();
            }
        }
        if let Some(size) = size {
            out.push(Noted {
                path: path.to_string(),
                size,
                sha256,
                id,
            });
        }
    }
    out
}

/// The one export of `path` in a result text.
fn noted(text: &str, path: &str) -> Result<Noted> {
    let all = exported(text);
    all.iter()
        .find(|n| n.path == path)
        .cloned()
        .with_context(|| format!("no export note for out/{path} in: {text:?}"))
}

/// A call's result must show that `/work/out` was prepared and listed on this runtime (the executor's `openat2` resolution answered).
fn assert_out_supported(text: &str) -> Result<()> {
    ensure!(
        !text.contains(CLEAR_REFUSAL)
            && !text.contains("/work/out could not be read")
            && !text.contains("unsupported"),
        "the sandbox runtime could not prepare or list /work/out: {text:?}"
    );
    Ok(())
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("building the test's tokio runtime")
}

fn http(timeout: Duration) -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder()
        .timeout(timeout)
        .build()
        .expect("a blocking reqwest client")
}

/// A response read in full: status, the two export headers, and the body.
struct Fetched {
    status: u16,
    sha_header: String,
    length: Option<u64>,
    body: Vec<u8>,
}

/// A content response streamed through a hasher, never held whole: status, headers, byte count and the sha256 of what arrived.
struct Streamed {
    status: u16,
    sha_header: String,
    length: Option<u64>,
    count: u64,
    sha256: String,
}

fn read_full(resp: reqwest::blocking::Response) -> Result<Fetched> {
    let status = resp.status().as_u16();
    let sha_header = resp
        .headers()
        .get("x-kubeclaw-export-sha256")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let length = resp.content_length();
    let body = resp.bytes().context("reading the body")?.to_vec();
    Ok(Fetched {
        status,
        sha_header,
        length,
        body,
    })
}

fn stream_hash(mut resp: reqwest::blocking::Response) -> Result<Streamed> {
    let status = resp.status().as_u16();
    let sha_header = resp
        .headers()
        .get("x-kubeclaw-export-sha256")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let length = resp.content_length();
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut count = 0u64;
    loop {
        let n = resp.read(&mut buf).context("reading the content stream")?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        count += n as u64;
    }
    Ok(Streamed {
        status,
        sha_header,
        length,
        count,
        sha256: hex::encode(hasher.finalize()),
    })
}

// ---------- the bucket ----------

/// The object count `garage bucket info` reports for the export bucket.
fn bucket_objects() -> Result<u64> {
    let out = kubectl(&[
        "-n",
        NAMESPACE,
        "exec",
        "deploy/kubeclaw-garage",
        "-c",
        "garage",
        "--",
        "/garage",
        "bucket",
        "info",
        BUCKET,
    ])?;
    out.lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            if k.trim().eq_ignore_ascii_case("objects") {
                v.split_whitespace().next()?.parse().ok()
            } else {
                None
            }
        })
        .with_context(|| format!("no Objects line in `garage bucket info {BUCKET}`: {out}"))
}

fn wait_bucket_objects(what: &str, budget: Duration, want: impl Fn(u64) -> bool) -> Result<u64> {
    wait_until(
        what,
        budget,
        Duration::from_secs(3),
        || {
            let n = bucket_objects()?;
            Ok(want(n).then_some(n))
        },
        || format!("bucket objects: {:?}", bucket_objects()),
    )
}

fn export_row(id: &str) -> Result<String> {
    psql_scalar(&format!(
        "SELECT coalesce((SELECT state || ' ' || size || ' ' || coalesce(encode(sha256, 'hex'), '-') FROM run_export WHERE id = '{id}'), 'gone')"
    ))
}

/// Waits until no export row is `erasing` or `uploading` (an earlier test's cleanup marks its rows `erasing` and the sweep removes their
/// objects), so the bucket count a test takes as its baseline does not drop under it.
fn settle_bucket() -> Result<()> {
    wait_until(
        "earlier export rows to be swept",
        SWEEP_BUDGET,
        Duration::from_secs(3),
        || {
            let n = psql_scalar("SELECT count(*) FROM run_export WHERE state <> 'ready'")?;
            Ok((n == "0").then_some(()))
        },
        || {
            format!("{:?}", psql_scalar("SELECT string_agg(state || ' ' || sweep_attempts, ', ') FROM run_export WHERE state <> 'ready'"))
        },
    )
}

// ---------- the cluster state of one test ----------

/// The seeded cluster state of one test. Field order is drop order: the adapters stop before their port-forward, the cleanup runs last.
struct World {
    adapter: ChannelHttpProcess,
    adapter_gone: ChannelHttpProcess,
    admin: AdminSession,
    /// `svc:echo`'s service token: the engine worker identity.
    svc_echo: String,
    svc_other: String,
    keys: Keys,
    broker_pf: PortForward,
    _coord_pf: PortForward,
    _credential_files: Vec<std::path::PathBuf>,
    _cleanup: Cleanup,
    _serial: std::sync::MutexGuard<'static, ()>,
}

/// Admin API keys (`Authorization: Bearer kcak_...`) of the users and operators.
struct Keys {
    user: String,
    user_b: String,
    op_read: String,
    op_admin: String,
    op_none: String,
}

fn put_json(admin: &AdminSession, subcommand: &[&str], body: &Value) -> Result<()> {
    let file = std::env::temp_dir().join(format!("{}.json", unique("rfe-put")));
    std::fs::write(&file, body.to_string())?;
    let path = file.to_string_lossy().to_string();
    let mut args: Vec<&str> = subcommand.to_vec();
    args.extend(["--file", &path, "--token", &admin.token]);
    let out = run_admin_cli(&admin.binary, &admin.addr, &args, None);
    let _ = std::fs::remove_file(&file);
    let (ok, stdout, stderr) = out?;
    ensure!(ok, "{subcommand:?} {body}: {stderr} {stdout}");
    Ok(())
}

fn cli(admin: &AdminSession, args: &[&str]) -> Result<(bool, String, String)> {
    let mut full: Vec<&str> = args.to_vec();
    full.extend(["--token", &admin.token]);
    run_admin_cli(&admin.binary, &admin.addr, &full, None)
}

fn seed_sandbox(name: &str, warm: &Value) -> Result<()> {
    let limits = json!({"timeout_seconds": 120, "cpu": "1", "memory": "1Gi", "output_max_bytes": 262144, "work_mib": 600});
    let commands = json!({"mode": "allowlist", "allow": ["/bin/sh", "/bin/dd", "/usr/bin/head", "/usr/bin/rev", "/usr/bin/sha256sum"]});
    let tag = psql_scalar(&format!(
        "INSERT INTO sandbox_manifest (name, image, description, commands, network, credentials, limits, approval, warm) \
         VALUES ('{name}', '{IMAGE}', 'e2e fixture export sandbox', '{commands}'::jsonb, 'none', '{{}}', '{limits}'::jsonb, 'never', '{warm}'::jsonb)"
    ))?;
    ensure!(
        tag == "INSERT 0 1",
        "seeding sandbox {name}: unexpected psql tag {tag:?}"
    );
    Ok(())
}

/// An operator: the user, the role with `permissions`, the binding and an API key. Re-runnable: what a crashed run left is reused.
fn operator(
    admin: &AdminSession,
    username: &str,
    role: &str,
    permissions: &Value,
) -> Result<String> {
    let (ok, _, err) = cli(admin, &["user", "create", "--username", username])?;
    ensure!(
        ok || err.contains("conflict"),
        "user create {username}: {err}"
    );
    put_json(
        admin,
        &["role", "put", role],
        &json!({ "permissions": permissions }),
    )?;
    let (ok, _, err) = cli(
        admin,
        &[
            "binding",
            "create",
            "--role",
            role,
            "--subject-kind",
            "user",
            "--subject",
            username,
        ],
    )?;
    ensure!(
        ok || err.contains("conflict"),
        "binding create {role} -> {username}: {err}"
    );
    api_key(admin, username)
}

fn api_key(admin: &AdminSession, username: &str) -> Result<String> {
    let (ok, key, err) = cli(
        admin,
        &[
            "api-key",
            "create",
            "--username",
            username,
            "--name",
            &unique("rfe"),
        ],
    )?;
    ensure!(
        ok && key.trim().starts_with("kcak_"),
        "api-key create for {username}: {err}"
    );
    Ok(key.trim().to_string())
}

impl World {
    fn new() -> Result<World> {
        ensure_control_plane()?;
        let serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
        let _ring = shared_ring();
        if wait_for_deployment("capability-echo", Duration::from_secs(120)) != RolloutOutcome::Ready
        {
            bail!("HARNESS_BROKEN: deployment/capability-echo never became Ready");
        }
        if wait_for_deployment("kubeclaw-garage", Duration::from_secs(120)) != RolloutOutcome::Ready
        {
            bail!("HARNESS_BROKEN: deployment/kubeclaw-garage never became Ready; run e2e/cluster-refresh.sh (harness_garage_up)");
        }
        Cleanup::sweep();
        let cleanup = Cleanup;
        settle_bucket()?;
        wait_until(
            "earlier warm pods to disappear",
            Duration::from_secs(120),
            Duration::from_secs(2),
            || {
                let pods = kubectl(&[
                    "-n",
                    NAMESPACE,
                    "get",
                    "pods",
                    "-l",
                    "kubeclaw.io/warm=true",
                    "-o",
                    "name",
                ])?;
                Ok(pods.trim().is_empty().then_some(()))
            },
            || "warm pods still listed".to_string(),
        )?;
        let admin = admin_session(ADMIN, ADMIN_PW)?;
        background_tasks_configured(&admin)?;
        put_json(
            &admin,
            &["agent-profile", "put", PROFILE],
            &json!({
                "description": "e2e run file export profile",
                "system_prompt": "Run the command you are given with the sandbox tool, then reply with its output.",
                "tools": [TOOL],
                "modes": "both",
            }),
        )?;
        seed_sandbox(
            SANDBOX,
            &json!({"idle_seconds": 300, "max_seconds": 1800, "scope": "task"}),
        )?;
        seed_sandbox(
            SANDBOX_CONV,
            &json!({"idle_seconds": 300, "max_seconds": 1800}),
        )?;
        let uses = |extra: Value| -> String {
            let mut u = json!({"tasks": true, "exports": true});
            if let Value::Object(m) = extra {
                for (k, v) in m {
                    u[k] = v;
                }
            }
            u.to_string()
        };
        let echo_uses = format!(
            "echo:{}",
            uses(json!({"agents": [{"profile": PROFILE, "tools": [TOOL], "approvals": true}]}))
        );
        let other_uses = format!("{OTHER_CAPABILITY}:{}", uses(json!({})));
        let grants = [
            "capability:echo".to_string(),
            "tool:kubeclaw/run_agent".to_string(),
            format!("agent:{PROFILE}"),
            format!("sandbox:{SANDBOX}"),
            format!("sandbox:{SANDBOX_CONV}"),
        ];
        let grant_refs: Vec<&str> = grants.iter().map(String::as_str).collect();
        let credential = seed_e2e_fixture_with_capability_and(
            CHANNEL,
            USER,
            &grant_refs,
            &[
                ("echo", ECHO_ENDPOINT, &[]),
                (OTHER_CAPABILITY, OTHER_ENDPOINT, &[]),
            ],
            &[
                "--capability-uses",
                &echo_uses,
                "--capability-uses",
                &other_uses,
            ],
        )?;
        // The erased user of an earlier run is disabled: enable it again before its channel is seeded (no-op when it is enabled or new).
        let _ = cli(&admin, &["user", "enable", GONE]);
        let sandbox_conv = format!("sandbox:{SANDBOX_CONV}");
        let credential_gone = seed_e2e_fixture_with_capability_and(
            CHANNEL_GONE,
            GONE,
            &[sandbox_conv.as_str()],
            &[],
            &[],
        )?;
        let files = vec![
            write_temp_credential("run-file-export", &credential),
            write_temp_credential("run-file-export-gone", &credential_gone),
        ];
        let coord_pf = PortForward::start("coordinator", 9000)?;
        let base = format!("http://127.0.0.1:{}", coord_pf.local_port);
        let binary = channel_http_binary()?;
        let adapter = ChannelHttpProcess::start(&binary, &base, CHANNEL, &files[0])?;
        let adapter_gone = ChannelHttpProcess::start(&binary, &base, CHANNEL_GONE, &files[1])?;
        let svc_echo = mint_service_token(&admin, "echo")?;
        let svc_other = mint_service_token(&admin, OTHER_CAPABILITY)?;
        let (ok, _, err) = cli(&admin, &["user", "create", "--username", USER_B])?;
        ensure!(
            ok || err.contains("conflict"),
            "user create {USER_B}: {err}"
        );
        let keys = Keys {
            user: api_key(&admin, USER)?,
            user_b: api_key(&admin, USER_B)?,
            op_read: operator(
                &admin,
                OP_READ,
                ROLE_READ,
                &json!([{"verb": "read", "resource": "admin:exports"}]),
            )?,
            op_admin: operator(
                &admin,
                OP_ADMIN,
                ROLE_ADMIN,
                &json!([{"verb": "read", "resource": "admin:exports"}, {"verb": "admin", "resource": "admin:exports"}]),
            )?,
            op_none: operator(
                &admin,
                OP_NONE,
                ROLE_NONE,
                &json!([{"verb": "read", "resource": "admin:tasks"}]),
            )?,
        };
        Ok(World {
            adapter,
            adapter_gone,
            admin,
            svc_echo,
            svc_other,
            keys,
            broker_pf: PortForward::start("broker", 8443)?,
            _coord_pf: coord_pf,
            _credential_files: files,
            _cleanup: cleanup,
            _serial: serial,
        })
    }

    fn gateway_url(&self) -> String {
        format!(
            "http://127.0.0.1:{}/kubeclaw-gateway",
            self.broker_pf.local_port
        )
    }

    /// One model turn of the user in `conv` calling `echo__slow_task`: a running capability task of that conversation exists afterwards.
    fn start_parent(&self, conv: &str) -> Result<Parent> {
        let ext = unique(EXT_PREFIX);
        let reply = self.adapter.say(
            NATIVE_USER,
            conv,
            &format!("CALL_TOOL:echo__slow_task:{{\"external_id\":\"{ext}\",\"deadline_seconds\":3600,\"description\":\"run file export parent\"}}"),
            &unique("rfe-key"),
        )?;
        ensure!(
            reply.contains("started:"),
            "PRECONDITION: capability-echo has no slow_task tool or the coordinator did not register the task (reply: {reply})"
        );
        let id = psql_scalar(&format!(
            "SELECT id FROM task WHERE capability = 'echo' AND external_id = '{ext}'"
        ))?;
        ensure!(!id.is_empty(), "no task row for external_id {ext}");
        Ok(Parent { ext, id })
    }

    /// Ends the parent as its engine would (202).
    fn complete(&self, p: &Parent) -> Result<()> {
        let (status, body) = gateway_post_via_broker(
            self.broker_pf.local_port,
            &format!("/v1/tasks/{}/complete", p.ext),
            &self.svc_echo,
            &json!({"content": [{"type": "text", "text": "engine finished"}], "isError": false}),
        )?;
        ensure!(
            status == 202,
            "completing the parent {}: {status} {body}",
            p.ext
        );
        Ok(())
    }

    fn engine(&self, p: &Parent) -> Engine {
        Engine::new(&self.gateway_url(), &self.svc_echo, &p.ext)
    }

    /// `POST /v1/tasks/:external_id/export-token` with `svc_token` and no body: (status, body).
    fn mint_export_token(&self, svc_token: &str, ext: &str) -> Result<(u16, String)> {
        let resp = http(Duration::from_secs(30))
            .post(format!(
                "{}/v1/tasks/{ext}/export-token",
                self.gateway_url()
            ))
            .header("x-kubeclaw-delegation", svc_token)
            .send()
            .context("POST export-token")?;
        Ok((resp.status().as_u16(), resp.text().unwrap_or_default()))
    }

    fn export_token_of(&self, svc_token: &str, ext: &str) -> Result<String> {
        let (status, body) = self.mint_export_token(svc_token, ext)?;
        ensure!(status == 201, "export-token for {ext}: {status} {body}");
        let v: Value = serde_json::from_str(&body)?;
        Ok(v["export_token"]
            .as_str()
            .context("export_token")?
            .to_string())
    }

    /// A gateway export route with a retrieval token (through the broker's passthrough, as a capability reaches it).
    fn gw(&self, method: reqwest::Method, path: &str, token: &str) -> Result<Fetched> {
        let resp = http(Duration::from_secs(60))
            .request(method, format!("{}{path}", self.gateway_url()))
            .header("x-kubeclaw-export-token", token)
            .send()
            .with_context(|| format!("{path} through the gateway"))?;
        read_full(resp)
    }

    fn gw_stream(&self, id: &str, token: &str) -> Result<Streamed> {
        let resp = http(Duration::from_secs(900))
            .get(format!("{}/v1/exports/{id}", self.gateway_url()))
            .header("x-kubeclaw-export-token", token)
            .send()
            .context("GET the export through the gateway")?;
        stream_hash(resp)
    }

    /// A user or admin route on the admin listener with an API key.
    fn api(&self, method: reqwest::Method, path: &str, key: &str) -> Result<Fetched> {
        let resp = http(Duration::from_secs(120))
            .request(method, format!("{}{path}", self.admin.addr))
            .bearer_auth(key)
            .send()
            .with_context(|| format!("{path} on the admin listener"))?;
        read_full(resp)
    }

    /// One live turn of `adapter`'s user in `conv` that makes one sandbox call with `sh -c script`; returns the reply.
    fn turn_sh(&self, adapter: &ChannelHttpProcess, conv: &str, script: &str) -> Result<String> {
        let text = format!(
            "CALL_TOOL:{TOOL}:{}",
            json!({"sandbox": SANDBOX_CONV, "argv": ["sh", "-c", script]})
        );
        let reply = adapter
            .say_in_background(NATIVE_USER, conv, &text, &unique("rfe-key"))
            .join()
            .map_err(|_| anyhow::anyhow!("the turn thread panicked"))??;
        ensure!(
            !reply.contains("unknown tool")
                && !reply.contains("not offered")
                && !reply.contains("is busy"),
            "the sandbox call failed: {reply:?}"
        );
        assert_out_supported(&reply)?;
        Ok(reply)
    }
}

// ---------- the SDK side (async), driven from blocking test code ----------

struct Engine {
    gateway_url: String,
    runs: AgentRuns,
    delegation: TaskDelegation,
}

/// A started run: its id and the retrieval token of the 202.
struct StartedRun {
    id: String,
    export_token: Option<String>,
}

impl Engine {
    fn new(gateway_url: &str, svc_token: &str, ext: &str) -> Engine {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .pool_max_idle_per_host(0)
            .timeout(Duration::from_secs(30))
            .build()
            .expect("an async reqwest client");
        Engine {
            gateway_url: gateway_url.to_string(),
            runs: AgentRuns::new(http.clone(), gateway_url),
            delegation: TaskDelegation::new(http, gateway_url, svc_token, ext),
        }
    }

    /// Starts a background run with a raw `POST /v1/agent-runs` (the SDK's view type does not carry `export_token`): 202 is required.
    fn start(&self, rt: &tokio::runtime::Runtime, task: &str, key: &str) -> Result<StartedRun> {
        let token = rt
            .block_on(self.delegation.token())
            .map_err(|e| anyhow::anyhow!("task delegation: {e:?}"))?;
        let mut attempts = 0;
        loop {
            let resp = http(Duration::from_secs(60))
                .post(format!("{}/v1/agent-runs", self.gateway_url))
                .header("x-kubeclaw-delegation", &token)
                .header("Idempotency-Key", key)
                .json(&json!({"background": true, "profile": PROFILE, "task": task}))
                .send()
                .context("POST /v1/agent-runs")?;
            let status = resp.status().as_u16();
            let body = resp.text().unwrap_or_default();
            if (status == 503 || body.contains("request_in_progress")) && attempts < 5 {
                attempts += 1;
                std::thread::sleep(Duration::from_secs(1));
                continue;
            }
            ensure!(status == 202, "starting a run: {status} {body}");
            let v: Value =
                serde_json::from_str(&body).with_context(|| format!("run view: {body}"))?;
            return Ok(StartedRun {
                id: v["id"].as_str().context("run id")?.to_string(),
                export_token: v["export_token"].as_str().map(str::to_string),
            });
        }
    }

    fn wait_terminal(&self, rt: &tokio::runtime::Runtime, id: &str) -> Result<RunView> {
        let deadline = Instant::now() + RUN_BUDGET;
        loop {
            let view = rt
                .block_on(
                    self.runs
                        .get(&self.delegation, id, Some(Duration::from_secs(25))),
                )
                .map_err(|e| anyhow::anyhow!("reading run {id}: {e:?}"))?;
            if view.terminal {
                return Ok(view);
            }
            ensure!(
                Instant::now() < deadline,
                "run {id} was not terminal within {RUN_BUDGET:?} (status {})",
                view.status
            );
        }
    }

    /// One background run that makes a single `sh -c script` call in `box-export`: (its run, the result text) once it completed cleanly.
    fn sandbox_run(
        &self,
        rt: &tokio::runtime::Runtime,
        key: &str,
        script: &str,
    ) -> Result<(StartedRun, String)> {
        let task = format!(
            "CALL_TOOL:{TOOL}:{}",
            json!({"sandbox": SANDBOX, "argv": ["sh", "-c", script]})
        );
        let started = self.start(rt, &task, key)?;
        let view = self.wait_terminal(rt, &started.id)?;
        ensure!(
            view.status == "completed" && view.is_error != Some(true),
            "the run {key} did not complete cleanly: {view:?}"
        );
        let result = view.result.clone().unwrap_or_default();
        ensure!(
            !result.contains("exit ")
                && !result.contains("is busy")
                && !result.contains("not offered")
                && !result.contains("unknown tool"),
            "the sandbox call of run {key} failed: {result:?}"
        );
        assert_out_supported(&result)?;
        Ok((started, result))
    }
}

/// The retention the coordinator runs with (`KUBECLAW_EXPORT_RETAIN_SECONDS`, default three days).
fn retain_seconds() -> Result<u64> {
    let v = kubectl(&[
        "-n",
        NAMESPACE,
        "get",
        "deployment",
        "coordinator",
        "-o",
        "jsonpath={.spec.template.spec.containers[?(@.name==\"coordinator\")].env[?(@.name==\"KUBECLAW_EXPORT_RETAIN_SECONDS\")].value}",
    ])?;
    Ok(v.trim().parse().unwrap_or(DEFAULT_RETAIN_SECONDS))
}

// ---------- tests ----------

/// The client-compatibility check (`kubeclaw-coordinator export-check`) inside the coordinator pod, with the overlay's settings, against
/// the Garage fixture: every call the export makes passes, including AbortMultipartUpload and a DeleteObject of a key that does not exist.
#[test]
fn the_store_check_passes_against_the_fixture() -> Result<()> {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    ensure_control_plane()?;
    settle_bucket()?;
    let before = bucket_objects()?;
    let out = kubectl(&[
        "-n",
        NAMESPACE,
        "exec",
        "deploy/coordinator",
        "-c",
        "coordinator",
        "--",
        "kubeclaw-coordinator",
        "export-check",
    ])
    .context("export-check exited non-zero")?;
    let lines: Vec<&str> = out
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    for call in [
        "probe",
        "put",
        "get",
        "create_multipart",
        "upload_part",
        "complete_multipart",
        "get_multipart",
        "create_multipart_for_abort",
        "abort_multipart",
        "delete",
        "delete_missing",
    ] {
        ensure!(
            lines.iter().any(|l| *l == format!("{call} ok")),
            "{call} did not pass: {out}"
        );
    }
    ensure!(
        lines.iter().all(|l| l.ends_with(" ok")),
        "every call passes: {out}"
    );
    // It leaves nothing behind.
    wait_bucket_objects(
        "the bucket count to return after the check",
        Duration::from_secs(60),
        |n| n <= before,
    )?;
    Ok(())
}

/// Acceptance 1: a capability-started background run writes 256 MiB of random bytes to /work/out; the move streams it over the pod's exec
/// channel into the bucket and removes it from the pod; after the task ended the capability reads it with the token of its 202, and the
/// bytes are identical (sha256 of what arrived = the sha256 the pod computed while writing = the header = the row), twice.
#[test]
fn a_256_mib_file_arrives_bit_identical_after_the_task_ended() -> Result<()> {
    let w = World::new()?;
    let rt = runtime()?;
    let p = w.start_parent(&unique("rfe-conv"))?;
    let engine = w.engine(&p);
    let before = bucket_objects()?;

    let script = format!(
        "mkdir -p /work/out && head -c {BIG} /dev/urandom | tee /work/out/big.bin | sha256sum"
    );
    let (started, result) = engine.sandbox_run(&rt, &format!("{}:big", p.ext), &script)?;
    let token = started.export_token.clone().context(
        "the 202 of a start by a capability that declares uses.exports carries export_token",
    )?;
    let note = noted(&result, "big.bin")?;
    ensure!(note.size == BIG, "size: {note:?}");
    // The pod's own sha256 of the bytes it wrote (sha256sum prints `<hex>  -`).
    ensure!(
        result.contains(&format!("{}  -", note.sha256)),
        "the sha256 the pod computed while writing must equal the note's: {result:?}"
    );
    ensure!(!result.contains("changed after it was read"), "{result:?}");
    // Moved, not copied: /work/out in the warm pod is empty right after the call.
    let pod = psql_scalar(&format!("SELECT pod_name FROM warm_sandbox WHERE sandbox = '{SANDBOX}' AND task_id = '{}' AND state <> 'stopping'", p.id))?;
    ensure!(!pod.is_empty(), "no warm pod for the task");
    let left = kubectl(&[
        "-n",
        NAMESPACE,
        "exec",
        &pod,
        "-c",
        "tool",
        "--",
        "sh",
        "-c",
        "ls -A /work/out 2>/dev/null; true",
    ])?;
    ensure!(
        left.trim().is_empty(),
        "the original must be removed from the pod: {left:?}"
    );
    ensure!(
        export_row(&note.id)? == format!("ready {BIG} {}", note.sha256),
        "row: {}",
        export_row(&note.id)?
    );
    wait_bucket_objects(
        "the object to be in the bucket",
        Duration::from_secs(60),
        |n| n > before,
    )?;

    // The task ends; the export stays readable for the retention window.
    w.complete(&p)?;
    wait_until(
        "the parent task to end",
        Duration::from_secs(60),
        Duration::from_secs(2),
        || {
            Ok(
                (psql_scalar(&format!("SELECT status FROM task WHERE id = '{}'", p.id))?
                    != "running")
                    .then_some(()),
            )
        },
        || {
            format!(
                "{:?}",
                psql_scalar(&format!("SELECT status FROM task WHERE id = '{}'", p.id))
            )
        },
    )?;
    let list = w.gw(reqwest::Method::GET, "/v1/exports", &token)?;
    ensure!(
        list.status == 200,
        "list: {} {}",
        list.status,
        String::from_utf8_lossy(&list.body)
    );
    let v: Value = serde_json::from_slice(&list.body)?;
    let item = v["items"]
        .as_array()
        .and_then(|a| a.iter().find(|i| i["id"] == note.id.as_str()))
        .with_context(|| format!("the export is listed: {v}"))?;
    ensure!(
        item["size"] == BIG && item["sha256"] == note.sha256.as_str() && item["path"] == "big.bin",
        "{item}"
    );
    for fetch in ["first", "second"] {
        let got = w.gw_stream(&note.id, &token)?;
        ensure!(got.status == 200, "{fetch} fetch: {}", got.status);
        ensure!(
            got.length == Some(BIG) && got.count == BIG,
            "{fetch} fetch length: {:?} / {}",
            got.length,
            got.count
        );
        ensure!(
            got.sha_header == note.sha256,
            "{fetch} fetch header: {}",
            got.sha_header
        );
        ensure!(
            got.sha256 == note.sha256,
            "{fetch} fetch: the bytes differ ({} vs {})",
            got.sha256,
            note.sha256
        );
    }
    // The capability deletes it (204); the sweep removes the object.
    let del = w.gw(
        reqwest::Method::DELETE,
        &format!("/v1/exports/{}", note.id),
        &token,
    )?;
    ensure!(del.status == 204, "capability delete: {}", del.status);
    wait_bucket_objects("the object to leave the bucket", SWEEP_BUDGET, |n| {
        n <= before
    })?;
    ensure!(export_row(&note.id)? == "gone", "{}", export_row(&note.id)?);
    Ok(())
}

/// Acceptance 2: only the owning capability (for its own task), the owning user and an operator with `read admin:exports` read an export.
/// A token of another task of the same capability, a token of another capability, another user and an operator without the resource get
/// the one 404 (gateway, user API) or 403 (admin route).
#[test]
fn isolation_across_capability_task_user_and_operator() -> Result<()> {
    let w = World::new()?;
    let rt = runtime()?;
    let conv = unique("rfe-conv");
    let a = w.start_parent(&conv)?;
    let b = w.start_parent(&conv)?;
    let (started, result) = w.engine(&a).sandbox_run(
        &rt,
        &format!("{}:a", a.ext),
        "mkdir -p /work/out && echo secret-a > /work/out/a.txt",
    )?;
    let token_a = started.export_token.context("export_token")?;
    let note = noted(&result, "a.txt")?;
    let item_path = format!("/v1/exports/{}", note.id);

    let own = w.gw(reqwest::Method::GET, &item_path, &token_a)?;
    ensure!(
        own.status == 200 && own.body == b"secret-a\n",
        "positive control: {} {:?}",
        own.status,
        own.body
    );
    ensure!(
        own.sha_header == note.sha256 && own.length == Some(9),
        "{} {:?}",
        own.sha_header,
        own.length
    );

    // Another task of the same capability.
    let token_b = w.export_token_of(&w.svc_echo, &b.ext)?;
    let other_task = w.gw(reqwest::Method::GET, &item_path, &token_b)?;
    ensure!(
        other_task.status == 404,
        "a token of another task: {}",
        other_task.status
    );
    let listed_b = w.gw(reqwest::Method::GET, "/v1/exports", &token_b)?;
    ensure!(
        listed_b.status == 200 && !String::from_utf8_lossy(&listed_b.body).contains(&note.id),
        "task B's list"
    );
    let del_b = w.gw(reqwest::Method::DELETE, &item_path, &token_b)?;
    ensure!(
        del_b.status == 404,
        "a token of another task cannot delete: {}",
        del_b.status
    );

    // Another capability, with a task of its own in the same conversation.
    let other_ext = unique(&format!("{EXT_PREFIX}other"));
    psql_scalar(&format!(
        "INSERT INTO task (source, capability, external_id, external_key, principal, channel_instance_id, conversation_ref, \
         conversation_id, origin_turn_id, description, deadline_at) \
         SELECT source, '{OTHER_CAPABILITY}', '{other_ext}', lower('{other_ext}'), principal, channel_instance_id, conversation_ref, \
         conversation_id, origin_turn_id, description, now() + interval '1 hour' FROM task WHERE id = '{}'",
        a.id
    ))?;
    let token_other = w.export_token_of(&w.svc_other, &other_ext)?;
    let other_cap = w.gw(reqwest::Method::GET, &item_path, &token_other)?;
    ensure!(
        other_cap.status == 404,
        "a token of another capability: {}",
        other_cap.status
    );
    // And the other capability cannot mint a token for echo's task.
    let (status, body) = w.mint_export_token(&w.svc_other, &a.ext)?;
    ensure!(status == 404, "another capability's task: {status} {body}");

    // Users and operators on the admin listener.
    let user_path = format!("/v1/exports/{}", note.id);
    let user_content = format!("/v1/exports/{}/content", note.id);
    let admin_path = format!("/admin/exports/{}", note.id);
    let admin_content = format!("/admin/exports/{}/content", note.id);
    for path in [&user_path, &user_content] {
        let got = w.api(reqwest::Method::GET, path, &w.keys.user_b)?;
        ensure!(got.status == 404, "another user {path}: {}", got.status);
    }
    for path in [&admin_path, &admin_content] {
        let got = w.api(reqwest::Method::GET, path, &w.keys.op_none)?;
        ensure!(
            got.status == 403,
            "an operator without admin:exports {path}: {}",
            got.status
        );
        let got = w.api(reqwest::Method::GET, path, &w.keys.user)?;
        ensure!(
            got.status == 403,
            "the owner on the admin route {path}: {}",
            got.status
        );
    }
    let owner = w.api(reqwest::Method::GET, &user_content, &w.keys.user)?;
    ensure!(
        owner.status == 200 && owner.body == b"secret-a\n",
        "the owning user: {} {:?}",
        owner.status,
        owner.body
    );
    let owner_item = w.api(reqwest::Method::GET, &user_path, &w.keys.user)?;
    let v: Value = serde_json::from_slice(&owner_item.body)?;
    ensure!(
        owner_item.status == 200 && v["capability"] == "echo",
        "the owner's item: {v}"
    );
    let op = w.api(reqwest::Method::GET, &admin_content, &w.keys.op_read)?;
    ensure!(
        op.status == 200 && op.body == b"secret-a\n" && op.sha_header == note.sha256,
        "operator read: {}",
        op.status
    );
    let op_item = w.api(reqwest::Method::GET, &admin_path, &w.keys.op_read)?;
    let v: Value = serde_json::from_slice(&op_item.body)?;
    ensure!(
        op_item.status == 200 && v["status"] == "ready",
        "operator item: {v}"
    );
    // Users have no delete; a reader cannot delete.
    let user_del = w.api(reqwest::Method::DELETE, &user_path, &w.keys.user)?;
    ensure!(
        user_del.status == 404 || user_del.status == 405,
        "a user delete: {}",
        user_del.status
    );
    let reader_del = w.api(reqwest::Method::DELETE, &admin_path, &w.keys.op_read)?;
    ensure!(
        reader_del.status == 403,
        "a reader delete: {}",
        reader_del.status
    );
    ensure!(
        export_row(&note.id)?.starts_with("ready "),
        "still ready: {}",
        export_row(&note.id)?
    );
    w.complete(&a)?;
    w.complete(&b)?;
    Ok(())
}

/// Acceptance 3: a file's bytes never reach the model, the logs or the database. The file holds a marker the pod makes with `rev` from a
/// reversed literal, so the marker itself is never in any request; the model sees the metadata line only.
#[test]
fn the_bytes_never_reach_model_context_logs_or_the_database() -> Result<()> {
    let w = World::new()?;
    let fake_llm = PortForward::start("fake-llm", 8080)?;
    let marker = format!("rfe-marker-{}", unique("m").trim_start_matches("m-"));
    let reversed: String = marker.chars().rev().collect();
    let conv = unique("rfe-conv");
    let calls_before = fake_llm_call_list(fake_llm.local_port)?.len();
    let reply = w.turn_sh(
        &w.adapter,
        &conv,
        &format!(
            "mkdir -p /work/out && echo {reversed} | rev > /work/out/marker.txt && echo written"
        ),
    )?;
    let note = noted(&reply, "marker.txt")?;
    ensure!(note.size == marker.len() as u64 + 1, "{note:?}");
    // Positive control: the export holds the marker.
    let got = w.api(
        reqwest::Method::GET,
        &format!("/v1/exports/{}/content", note.id),
        &w.keys.user,
    )?;
    ensure!(
        got.status == 200 && got.body == format!("{marker}\n").as_bytes(),
        "the export holds the marker: {} {:?}",
        got.status,
        got.body
    );

    // Model context. fake-llm records a request's `system` but never its `messages`, so what the model was given for the call is read
    // from its reply instead: the ordinary tool-result rule answers `tool result received: <the tool_result content, verbatim>`. The rest
    // of the turn's context is the user's own text (which carries only the reversed literal) and the system prompts recorded below.
    ensure!(
        reply.contains("tool result received:"),
        "positive control: the reply echoes the tool result the model was given: {reply:?}"
    );
    ensure!(
        reply.contains(&format!("export {}", note.id)),
        "the model sees the metadata line: {reply:?}"
    );
    ensure!(
        !reply.contains(&marker),
        "the marker reached the model: {reply:?}"
    );
    let calls = fake_llm_call_list(fake_llm.local_port)?;
    let ours: Vec<String> = calls[calls_before.min(calls.len())..]
        .iter()
        .filter(|c| c["path"] == "/v1/messages")
        .map(Value::to_string)
        .collect();
    ensure!(
        !ours.is_empty(),
        "positive control: the turn's model requests were recorded"
    );
    ensure!(
        ours.iter().all(|c| !c.contains(&marker)),
        "the marker reached a model request"
    );
    // The stored tool row and transcript carry the metadata line, not the bytes.
    let tool_rows = psql_scalar(&format!(
        "SELECT coalesce(string_agg(m.content::text, E'\\n'), '') FROM message m JOIN conversation c ON c.id = m.conversation_id \
         WHERE c.channel_instance_id = '{CHANNEL}' AND c.conversation_ref = '{conv}'"
    ))?;
    ensure!(
        tool_rows.contains(&note.id),
        "the tool row keeps the metadata line: {tool_rows}"
    );
    ensure!(
        !tool_rows.contains(&marker),
        "the marker is in a message row"
    );
    // Logs and the whole database.
    let logs = coordinator_logs_all()?;
    ensure!(
        !logs.trim().is_empty(),
        "an empty coordinator log would make the check vacuous"
    );
    ensure!(
        !logs.contains(&marker),
        "the marker is in the coordinator log"
    );
    assert_absent_from_logs(&marker, &["broker"])?;
    assert_absent_from_postgres(&marker)?;
    Ok(())
}

/// A live chat turn's export belongs to its user and the operators: the user and a reader read it, no capability token does (a turn anchor
/// has no task to mint for), an operator's delete takes the object out of the bucket within two sweep ticks, and the sweep treats an
/// erasing row whose object is already gone (S3 answers a delete of a missing key) as done.
#[test]
fn a_live_turn_export_is_for_its_user_and_operators_only() -> Result<()> {
    let w = World::new()?;
    let conv = unique("rfe-conv");
    let before = bucket_objects()?;
    let reply = w.turn_sh(
        &w.adapter,
        &conv,
        "mkdir -p /work/out && echo from-a-turn > /work/out/turn.txt",
    )?;
    let note = noted(&reply, "turn.txt")?;
    let anchor = psql_scalar(&format!(
        "SELECT coalesce(anchor_turn, '') || '|' || coalesce(capability, '') || '|' || coalesce(anchor_task::text, '') || coalesce(anchor_run::text, '') \
         FROM run_export WHERE id = '{}'",
        note.id
    ))?;
    let turn_id = anchor.split('|').next().unwrap_or_default().to_string();
    ensure!(
        !turn_id.is_empty() && anchor.ends_with("||"),
        "a turn anchor, no capability, no task or run: {anchor}"
    );
    wait_bucket_objects(
        "the object to be in the bucket",
        Duration::from_secs(60),
        |n| n > before,
    )?;

    let user = w.api(
        reqwest::Method::GET,
        &format!("/v1/exports/{}/content", note.id),
        &w.keys.user,
    )?;
    ensure!(
        user.status == 200 && user.body == b"from-a-turn\n",
        "the user: {}",
        user.status
    );
    let filtered = w.api(
        reqwest::Method::GET,
        &format!("/v1/exports?turn={turn_id}"),
        &w.keys.user,
    )?;
    ensure!(
        filtered.status == 200 && String::from_utf8_lossy(&filtered.body).contains(&note.id),
        "the turn filter lists it"
    );
    let op = w.api(
        reqwest::Method::GET,
        &format!("/admin/exports/{}/content", note.id),
        &w.keys.op_read,
    )?;
    ensure!(
        op.status == 200 && op.body == b"from-a-turn\n",
        "a reader: {}",
        op.status
    );
    // No capability: a token of an echo task finds nothing, and there is no task of the turn to mint a token for.
    let p = w.start_parent(&conv)?;
    let token = w.export_token_of(&w.svc_echo, &p.ext)?;
    let cap = w.gw(
        reqwest::Method::GET,
        &format!("/v1/exports/{}", note.id),
        &token,
    )?;
    ensure!(cap.status == 404, "a capability token: {}", cap.status);
    let (status, _) = w.mint_export_token(&w.svc_echo, &turn_id)?;
    ensure!(status == 404, "nothing to mint for a turn: {status}");

    // The operator deletes it (204, and again 204); the object leaves the bucket and the user reads 404.
    let del = w.api(
        reqwest::Method::DELETE,
        &format!("/admin/exports/{}", note.id),
        &w.keys.op_admin,
    )?;
    ensure!(del.status == 204, "operator delete: {}", del.status);
    let again = w.api(
        reqwest::Method::DELETE,
        &format!("/admin/exports/{}", note.id),
        &w.keys.op_admin,
    )?;
    ensure!(again.status == 204, "a repeated delete: {}", again.status);
    let gone = w.api(
        reqwest::Method::GET,
        &format!("/v1/exports/{}", note.id),
        &w.keys.user,
    )?;
    ensure!(
        gone.status == 404,
        "the user after the delete: {}",
        gone.status
    );
    wait_bucket_objects(
        "the deleted object to leave the bucket",
        SWEEP_BUDGET,
        |n| n <= before,
    )?;
    wait_until(
        "the deleted row to go",
        SWEEP_BUDGET,
        Duration::from_secs(3),
        || Ok((export_row(&note.id)? == "gone").then_some(())),
        || format!("{:?}", export_row(&note.id)),
    )?;

    // An erasing row whose object never existed: the store answers the delete of a missing key, and the sweep removes the row.
    let ghost = psql_scalar("SELECT gen_random_uuid()")?;
    let tag = psql_scalar(&format!(
        "INSERT INTO run_export (id, anchor_turn, principal, sandbox, path, size, object_key, state) \
         SELECT '{ghost}', 'rfe-ghost-turn', id, '{SANDBOX_CONV}', '[erased]', 0, 'kubeclaw-exports/turn/rfe-ghost/{ghost}', 'erasing' \
         FROM \"user\" WHERE username = '{USER}'"
    ))?;
    ensure!(tag == "INSERT 0 1", "seeding the ghost row: {tag}");
    wait_until(
        "the sweep to drop the row of a missing object",
        SWEEP_BUDGET,
        Duration::from_secs(3),
        || Ok((export_row(&ghost)? == "gone").then_some(())),
        || {
            format!(
                "{:?}",
                psql_scalar(&format!(
                    "SELECT sweep_attempts FROM run_export WHERE id = '{ghost}'"
                ))
            )
        },
    )?;
    w.complete(&p)?;
    Ok(())
}

/// A model-started run's export (a foreground subagent of a live turn: a run anchor, no capability) is readable by its user and no
/// capability; it expires with the retention after the run ended (the end is backdated through psql, as the suite seeds rows), and a user's
/// erasure takes their exports with it.
#[test]
fn a_model_run_export_expires_and_is_erased() -> Result<()> {
    let w = World::new()?;
    let conv = unique("rfe-conv");
    let before = bucket_objects()?;
    let inner = format!(
        "CALL_TOOL:{TOOL}:{}",
        json!({"sandbox": SANDBOX_CONV, "argv": ["sh", "-c", "mkdir -p /work/out && echo from-a-run > /work/out/run.txt"]})
    );
    let reply = w
        .adapter
        .say_in_background(
            NATIVE_USER,
            &conv,
            &format!(
                "CALL_TOOL:kubeclaw/run_agent:{}",
                json!({"profile": PROFILE, "task": inner})
            ),
            &unique("rfe-key"),
        )
        .join()
        .map_err(|_| anyhow::anyhow!("the turn thread panicked"))??;
    let user_id = psql_scalar(&format!(
        "SELECT id FROM \"user\" WHERE username = '{USER}'"
    ))?;
    let row = psql_scalar(&format!(
        "SELECT id || '|' || anchor_run || '|' || coalesce(capability, '') FROM run_export WHERE principal = '{user_id}' AND anchor_run IS NOT NULL \
         AND path = 'run.txt' AND state = 'ready' ORDER BY created_at DESC LIMIT 1"
    ))?;
    let parts: Vec<&str> = row.split('|').collect();
    ensure!(
        parts.len() == 3 && parts[2].is_empty(),
        "a run-anchored export with no capability (reply {reply:?}): {row:?}"
    );
    let (id, run) = (parts[0].to_string(), parts[1].to_string());
    wait_bucket_objects(
        "the object to be in the bucket",
        Duration::from_secs(60),
        |n| n > before,
    )?;
    let user = w.api(
        reqwest::Method::GET,
        &format!("/v1/exports/{id}/content"),
        &w.keys.user,
    )?;
    ensure!(
        user.status == 200 && user.body == b"from-a-run\n",
        "the user: {}",
        user.status
    );
    let listed = w.api(
        reqwest::Method::GET,
        &format!("/admin/exports?run={run}"),
        &w.keys.op_read,
    )?;
    ensure!(
        listed.status == 200 && String::from_utf8_lossy(&listed.body).contains(&id),
        "the admin run filter"
    );
    let p = w.start_parent(&conv)?;
    let token = w.export_token_of(&w.svc_echo, &p.ext)?;
    let cap = w.gw(reqwest::Method::GET, &format!("/v1/exports/{id}"), &token)?;
    ensure!(
        cap.status == 404,
        "no capability reads a model-started run's export: {}",
        cap.status
    );
    w.complete(&p)?;

    // Retention: the run ended `retain + 60 s` ago -> the sweep expires the row and deletes the object.
    let ended = psql_scalar(&format!(
        "SELECT ended_at IS NOT NULL FROM agent_run WHERE id = '{run}'"
    ))?;
    ensure!(ended == "t", "the subagent run has ended: {ended}");
    let back = retain_seconds()? + 60;
    psql_scalar(&format!(
        "UPDATE agent_run SET started_at = now() - interval '{} seconds', ended_at = now() - interval '{back} seconds' WHERE id = '{run}'",
        back + 60
    ))?;
    wait_bucket_objects(
        "the expired object to leave the bucket",
        SWEEP_BUDGET,
        |n| n <= before,
    )?;
    wait_until(
        "the expired row to go",
        SWEEP_BUDGET,
        Duration::from_secs(3),
        || Ok((export_row(&id)? == "gone").then_some(())),
        || format!("{:?}", export_row(&id)),
    )?;
    let after = w.api(
        reqwest::Method::GET,
        &format!("/v1/exports/{id}"),
        &w.keys.user,
    )?;
    ensure!(after.status == 404, "after expiry: {}", after.status);

    // Erasure: a throwaway user's live-turn export; the operator disables and erases the user; the object leaves the bucket.
    let before = bucket_objects()?;
    let reply = w.turn_sh(
        &w.adapter_gone,
        &unique("rfe-conv"),
        "mkdir -p /work/out && echo erase-me > /work/out/gone.txt",
    )?;
    let note = noted(&reply, "gone.txt")?;
    wait_bucket_objects(
        "the object to be in the bucket",
        Duration::from_secs(60),
        |n| n > before,
    )?;
    let (ok, _, err) = cli(&w.admin, &["user", "disable", GONE])?;
    ensure!(ok, "disable {GONE}: {err}");
    let (ok, out, err) = cli(&w.admin, &["user", "erase", GONE])?;
    ensure!(ok, "erase {GONE}: {err} {out}");
    let row = export_row(&note.id)?;
    ensure!(
        row == "gone" || row.starts_with("erasing "),
        "the erase marks the row: {row}"
    );
    let path = psql_scalar(&format!(
        "SELECT coalesce((SELECT path FROM run_export WHERE id = '{}'), '[erased]')",
        note.id
    ))?;
    ensure!(path == "[erased]", "the erase scrubs the path: {path}");
    wait_bucket_objects(
        "the erased user's object to leave the bucket",
        SWEEP_BUDGET,
        |n| n <= before,
    )?;
    wait_until(
        "the erased row to go",
        SWEEP_BUDGET,
        Duration::from_secs(3),
        || Ok((export_row(&note.id)? == "gone").then_some(())),
        || format!("{:?}", export_row(&note.id)),
    )?;
    let op = w.api(
        reqwest::Method::GET,
        &format!("/admin/exports/{}", note.id),
        &w.keys.op_read,
    )?;
    ensure!(
        op.status == 404,
        "the operator after the erase: {}",
        op.status
    );
    Ok(())
}

/// Clear before, export after, on one conversation pod: a call's files that cannot be exported (a symlink, a FIFO) stay until the next
/// call, whose clear removes them before its command runs, so they are neither read by that call nor exported under its anchor; files
/// elsewhere in /work are kept.
#[test]
fn a_shared_conversation_pod_is_cleared_before_each_call() -> Result<()> {
    let w = World::new()?;
    let conv = unique("rfe-conv");
    let first = w.turn_sh(
        &w.adapter,
        &conv,
        "mkdir -p /work/out/d && echo kept > /work/keep.txt && echo one > /work/out/d/one.txt && ln -s /work/keep.txt /work/out/link && mkfifo /work/out/pipe && echo written",
    )?;
    let one = noted(&first, "d/one.txt")?;
    ensure!(one.size == 4, "{one:?}");
    for name in ["link", "pipe"] {
        ensure!(
            first.contains(&format!("[not exported out/{name}: not a regular file;")),
            "out/{name} is noted as not exported: {first:?}"
        );
    }
    let rows = psql_scalar(&format!(
        "SELECT count(*) FROM warm_sandbox w JOIN conversation c ON c.id = w.conversation_id \
         WHERE w.sandbox = '{SANDBOX_CONV}' AND c.channel_instance_id = '{CHANNEL}' AND c.conversation_ref = '{conv}' AND w.state <> 'stopping'"
    ))?;
    ensure!(rows == "1", "one conversation pod: {rows}");
    let second = w.turn_sh(
        &w.adapter,
        &conv,
        "ls -A /work/out 2>/dev/null; echo listed; cat /work/keep.txt",
    )?;
    let lines: Vec<&str> = second
        .lines()
        .map(|l| l.strip_prefix("tool result received: ").unwrap_or(l).trim())
        .collect();
    ensure!(
        lines.contains(&"listed") && lines.contains(&"kept"),
        "{second:?}"
    );
    for name in ["link", "pipe", "d", "one.txt"] {
        ensure!(
            !lines.contains(&name),
            "out/{name} survived into the next call: {second:?}"
        );
    }
    ensure!(
        exported(&second).is_empty() && !second.contains("[not exported"),
        "the second call exports nothing: {second:?}"
    );
    let same = psql_scalar(&format!(
        "SELECT count(*) FROM warm_sandbox w JOIN conversation c ON c.id = w.conversation_id \
         WHERE w.sandbox = '{SANDBOX_CONV}' AND c.channel_instance_id = '{CHANNEL}' AND c.conversation_ref = '{conv}' AND w.state <> 'stopping'"
    ))?;
    ensure!(same == "1", "still the one pod: {same}");
    Ok(())
}

#[test]
fn the_note_parser_reads_paths_with_spaces_and_the_changed_suffix() {
    let id = "0b9f6d1e-1111-2222-3333-444455556666";
    let text = format!(
        "tool result received: x\n[exported out/a b/c.bin: 12 bytes, sha256 {}, export {id}]\n\
         [exported out/d: 3 bytes, sha256 {}, export {id}; the file was changed after it was read; it will be deleted before the next command in this sandbox]",
        "ab".repeat(32),
        "cd".repeat(32)
    );
    let all = exported(&text);
    assert_eq!(all.len(), 2, "{all:?}");
    assert_eq!(
        all[0],
        Noted {
            path: "a b/c.bin".into(),
            size: 12,
            sha256: "ab".repeat(32),
            id: id.into()
        }
    );
    assert_eq!(all[1].path, "d");
    assert_eq!(all[1].id, id);
}

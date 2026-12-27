//! #118 end to end: the G6a vehicle (`capability-external`) is registered with `user_credentials: [ucr-tmpl]`; a DIRECT turn as a keyed user
//! reaches the upstream echo THROUGH the broker with that user's secret; an unkeyed user and a scheduled turn are refused before any request.
//! Needs the cluster from `cd e2e && ./cluster-up.sh` (images via `e2e/build-images.sh`, which rebuilds reference/capability-external,
//! and `bash e2e/secret-backends-up.sh pre` for the `acme-https-ext` upstream fixture).
//! Both principals are fresh users of this suite (never the shared device fixture user, which other suites disable).
//! ORDER: the `zz_restore_default_cluster` test relies on libtest running tests in name order, i.e. `-- --test-threads=1` (the gate does this).
mod support;

use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use support::device::*;
use support::*;

static SERIAL: Mutex<()> = Mutex::new(());

const EXT_NS: &str = "kubeclaw-e2e-ext";
const CAP: &str = "external";
const SA: &str = "capability-external";
const ENDPOINT: &str = "http://capability-external.kubeclaw-e2e-ext.svc.cluster.local:8080/mcp";
const DIGEST: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
const TMPL: &str = "ucr-tmpl";
const USER_A: &str = "ucr-user-a";
const ACI_A: &str = "0b1c2d3e-5b5b-4000-8000-0000000000c2";
const WHO_A: &str = ACI_A;
const USER_B: &str = "ucr-user-b";
const ACI_B: &str = "0b1c2d3e-5b5b-4000-8000-0000000000c3";
const WHO_B: &str = ACI_B;
const ACME: &str = "api.acme.test";
const ACME_PORT: u16 = 8443;
const ADMIN_USER: &str = "ucr-admin";
const ADMIN_PW: &str = "ucr-admin-pw-e2e";
const ROLE: &str = "ucr-role";
/// The device channel is adapter-attested: its GLOBAL `attested-ceiling` role must also hold what the users are granted (the other half
/// of the intersection `authorize()` requires), else `capability:external` is hidden from the model.
const CEILING: &[&str] = &[
    "capability:external",
    "credential:ucr-tmpl",
    "tool:kubeclaw/schedule_turn",
    "secret:user",
];

fn acme_url() -> String {
    format!("https://{ACME}:{ACME_PORT}")
}

// ---------- one replaceable admin session ----------

static ADMIN: Mutex<Option<AdminSession>> = Mutex::new(None);

fn refresh_admin() -> Result<()> {
    let session = admin_session(ADMIN_USER, ADMIN_PW)?;
    *ADMIN.lock().unwrap_or_else(|p| p.into_inner()) = Some(session);
    Ok(())
}

/// `kubeclaw-admin <args> --token ..`: (success, stdout, stderr). A refusal is a normal `Ok((false, ..))`.
fn admin_run(args: &[&str], stdin: Option<&str>) -> Result<(bool, String, String)> {
    let guard = ADMIN.lock().unwrap_or_else(|p| p.into_inner());
    let a = guard
        .as_ref()
        .context("the admin session is not initialised")?;
    let mut full: Vec<&str> = args.to_vec();
    full.extend(["--token", &a.token]);
    run_admin_cli(&a.binary, &a.addr, &full, stdin)
}

fn admin_ok(args: &[&str]) -> Result<String> {
    let (ok, out, err) = admin_run(args, None)?;
    ensure!(ok, "kubeclaw-admin {args:?} failed: {err}");
    Ok(out)
}

// ---------- the vehicle ----------

fn external_manifest(user_credentials: &[&str]) -> Value {
    json!({
        "name": CAP, "image": format!("registry.example/{CAP}@sha256:{DIGEST}"),
        "endpoint": ENDPOINT, "credentials": [], "user_credentials": user_credentials, "hooks": [],
        "workload": {"namespace": EXT_NS, "service_account": SA}
    })
}

fn tmp_json(name: &str, v: &Value) -> std::path::PathBuf {
    let p = std::env::temp_dir().join(format!(
        "kubeclaw-e2e-ucr-{name}-{}.json",
        std::process::id()
    ));
    std::fs::write(&p, v.to_string()).expect("write temp json");
    p
}

/// The namespace, the label, the vehicle and the rendered reference policy: created once per run.
fn ext_ready() -> Result<()> {
    static READY: OnceLock<Result<(), String>> = OnceLock::new();
    READY
        .get_or_init(|| {
            (|| -> Result<()> {
                let _ = kubectl(&[
                    "delete",
                    "namespace",
                    EXT_NS,
                    "--ignore-not-found",
                    "--wait=true",
                    "--timeout=120s",
                ]);
                kubectl(&["create", "namespace", EXT_NS])?;
                kubectl(&[
                    "label",
                    "namespace",
                    EXT_NS,
                    "kubeclaw.io/capability-namespace=true",
                ])?;
                kubectl_apply_in(
                    EXT_NS,
                    include_str!("../manifests/capability-external.yaml"),
                )?;
                let policy =
                    include_str!("../../deploy/reference/capability-namespace-networkpolicy.yaml")
                        .replace("KUBECLAW_NS", NAMESPACE)
                        .replace("CAPABILITY_PORT", "8080");
                kubectl_apply_in(EXT_NS, &policy)?;
                kubectl(&[
                    "-n",
                    EXT_NS,
                    "rollout",
                    "status",
                    "deployment/capability-external",
                    "--timeout=240s",
                ])?;
                Ok(())
            })()
            .map_err(|e| format!("{e:#}"))
        })
        .clone()
        .map_err(|e| anyhow::anyhow!(e))
}

fn user_id(username: &str) -> Result<String> {
    let id = psql_scalar(&format!(
        r#"SELECT id FROM "user" WHERE username = '{username}'"#
    ))?;
    ensure!(!id.is_empty(), "no user {username}");
    Ok(id)
}

/// The echo fixture's JSON out of a tool-result reply.
fn echoed(text: &str) -> Result<Value> {
    first_json_object(text).with_context(|| format!("no JSON object in the tool result: {text}"))
}

fn echoed_header(v: &Value, name: &str) -> Option<String> {
    v["headers"][name][0].as_str().map(str::to_string)
}

fn bearer(key: &str) -> Option<String> {
    Some(format!("Bearer {key}"))
}

/// A turn as `who`; a consumed `/secret` refusal carries its words in `error_message`, so they are moved into `text`.
fn say_kind(who: &str, conv: &str, kind: &str, text: &str) -> Result<Reply> {
    let mut reply = device_env().say_full(who, conv, kind, text, "", &unique("m"))?;
    if reply.text.is_empty() {
        if let Some(m) = &reply.error_message {
            reply.text = m.clone();
        }
    }
    Ok(reply)
}

/// Read-modify-write on the GLOBAL `attested-ceiling` role through THIS suite's admin session (`set_ceiling_role` would use the device
/// fixture's port-forward, which dies with the coordinator restarts above). `role put` REPLACES the set. Serial suite only.
fn set_ceiling(add: &[&str], remove: &[&str]) -> Result<()> {
    let current: Value = serde_json::from_str(&admin_ok(&["role", "get", "attested-ceiling"])?)?;
    let mut perms: Vec<Value> = current["permissions"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    perms.retain(|p| !(p["verb"] == "invoke" && remove.iter().any(|r| p["resource"] == *r)));
    for r in add {
        if !perms
            .iter()
            .any(|p| p["verb"] == "invoke" && p["resource"] == *r)
        {
            perms.push(json!({"verb": "invoke", "resource": r}));
        }
    }
    let file = tmp_json("ceiling", &json!({"permissions": perms}));
    let out = admin_ok(&[
        "role",
        "put",
        "attested-ceiling",
        "--file",
        file.to_str().unwrap(),
    ]);
    let _ = std::fs::remove_file(&file);
    out.map(|_| ())
}

// ---------- backend and policy switches (the shared bodies live in support/backend.rs) ----------

/// After a coordinator restart the admin port-forward is dead and the vehicle detached until it reconnects.
fn after_restart() -> Result<()> {
    refresh_admin()?;
    support::await_vehicle(device_env(), ACI_A)
}

fn ensure_backend(name: &str) -> Result<()> {
    support::ensure_backend(name, &after_restart)
}

fn ensure_policy(present: bool) -> Result<()> {
    support::ensure_policy(present, &after_restart)
}

// ---------- environment ----------

struct Env {
    uid_a: String,
    /// Declared before `_serial`, so the sweep runs while the suite still holds the lock.
    _restore: SweepOnly,
    _serial: std::sync::MutexGuard<'static, ()>,
}

fn configured() -> Result<()> {
    let up = std::process::Command::new("docker")
        .args(["inspect", "-f", "{{.State.Running}}", "acme-https-ext"])
        .output()
        .context("docker inspect")?;
    ensure!(
        String::from_utf8_lossy(&up.stdout).trim() == "true",
        "PRECONDITION: the acme-https-ext fixture is not running: `bash e2e/secret-backends-up.sh pre`"
    );
    Ok(())
}

/// Creates (or reuses) a fresh user of this suite, links it to a native identity on the attested instance and gives it quota.
fn fresh_user(username: &str, aci: &str) -> Result<String> {
    let _ = admin_run(&["user", "create", "--username", username], None)?; // 409 on a re-run is fine
    let uid = user_id(username)?;
    let provider = format!("channel:{DEVICE_INSTANCE}");
    let _ = admin_run(
        &["unlink-identity", "--provider", &provider, "--subject", aci],
        None,
    )?;
    let (ok, _, err) = admin_run(
        &[
            "link-identity",
            "--provider",
            &provider,
            "--subject",
            aci,
            "--username",
            username,
        ],
        None,
    )?;
    ensure!(ok, "linking {aci} to {username} failed: {err}");
    psql_scalar(&format!(
        "INSERT INTO quota_bucket (principal, kind, tokens, capacity, refill_per_second, updated_at) \
         VALUES ('{uid}', 'llm_turn', 1000, 1000, 10, now()) \
         ON CONFLICT (principal, kind) WHERE channel_instance_id IS NULL \
         DO UPDATE SET tokens = 1000, capacity = 1000, refill_per_second = 10, updated_at = now()"
    ))?;
    Ok(uid)
}

fn env() -> Result<Env> {
    let serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    ensure_control_plane()?; // REQUIRED before any registration
    let _ring = shared_ring();
    configured()?;
    let _dev = device_env(); // brings the attested device vehicle up
    refresh_admin()?;
    let uid_a = fresh_user(USER_A, ACI_A)?;
    let uid_b = fresh_user(USER_B, ACI_B)?;
    // A per-user template stores keys, which the default `file` backend cannot: switch both deployments to `kubernetes` (and make
    // sure the boundary policy ConfigMap, which allows the private acme upstream, is present), as secret_backends.rs `prep` does.
    // The switches are no-ops when the cluster is already there; `zz_restore_default_cluster` puts `file` back once, at the end.
    let restore = SweepOnly;
    ensure_policy(true)?;
    ensure_backend("kubernetes")?;
    ext_ready()?;
    sweep();
    set_ceiling(CEILING, &[])?;
    // the operator template, and ONE role (credential + capability grants) bound to both users AND the device instance
    // (both halves of the intersection `authorize()` requires)
    admin_ok(&[
        "service",
        "add",
        TMPL,
        "--url",
        &acme_url(),
        "--auth",
        "bearer",
        "--per-user",
    ])?;
    psql_scalar(&format!("DELETE FROM role WHERE name = '{ROLE}'"))?;
    psql_scalar(&format!("INSERT INTO role (name) VALUES ('{ROLE}')"))?;
    for r in [
        format!("credential:{TMPL}"),
        format!("capability:{CAP}"),
        "tool:kubeclaw/schedule_turn".to_string(),
        "secret:user".to_string(),
    ] {
        psql_scalar(&format!(
            "INSERT INTO role_permission (role_id, verb, resource) SELECT id, 'invoke', '{r}' FROM role WHERE name = '{ROLE}'"
        ))?;
    }
    for uid in [&uid_a, &uid_b] {
        psql_scalar(&format!(
            "INSERT INTO role_binding (role_id, subject_kind, subject_id) SELECT id, 'user', '{uid}' FROM role WHERE name = '{ROLE}'"
        ))?;
    }
    psql_scalar(&format!(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) SELECT id, 'channel_instance', '{DEVICE_INSTANCE}' FROM role WHERE name = '{ROLE}'"
    ))?;
    // `external` registered WITH the declaration (a put is a full replace)
    let file = tmp_json("manifest", &external_manifest(&[TMPL]));
    admin_ok(&[
        "registry",
        "put",
        "capability",
        "--file",
        file.to_str().unwrap(),
    ])?;
    let _ = admin_run(&["user", "enable", &format!("svc:{CAP}")], None);
    Ok(Env {
        uid_a,
        _restore: restore,
        _serial: serial,
    })
}

/// Removes everything this suite creates (backend-first through the real route, then SQL for stragglers). e2e cluster only.
fn sweep() {
    let ids =
        psql_scalar(&format!("SELECT id FROM service WHERE name = '{TMPL}'")).unwrap_or_default();
    for id in ids.lines().filter(|l| !l.is_empty()) {
        let _ = admin_run(&["service", "rm", id], None);
        let _ = psql_scalar(&format!("DELETE FROM secret_meta WHERE key = '{id}'"));
    }
    for sql in [
        format!("DELETE FROM service WHERE name = '{TMPL}'"),
        format!("DELETE FROM role WHERE name = '{ROLE}'"),
    ] {
        let _ = psql_scalar(&sql);
    }
}

/// On drop (also on panic): sweep this suite's rows. The backend, policy, ceiling grants and `external`'s declaration stay as the
/// next test needs them (every `env()` sets its own); `zz_restore_default_cluster` puts them back once.
struct SweepOnly;
impl Drop for SweepOnly {
    fn drop(&mut self) {
        sweep();
    }
}

fn call(conv: &str, who: &str, kind: &str) -> Result<Reply> {
    say_kind(
        who,
        conv,
        kind,
        &format!("CALL_TOOL:{CAP}__user_service:{{}}"),
    )
}

#[test]
fn a_keyed_direct_turn_reaches_the_upstream_as_that_user_and_the_broker_log_names_the_turn(
) -> Result<()> {
    let e = env()?;
    let conv = unique("conv-ucr");
    let key_a = unique("sk-ucr-a");
    let stored = say_kind(WHO_A, &conv, "direct", &format!("/secret {TMPL} {key_a}"))?;
    ensure!(stored.text.contains("Stored your key"), "{}", stored.text);
    let reply = call(&conv, WHO_A, "direct")?;
    ensure!(
        reply.text.contains("user_service status=200"),
        "{}",
        reply.text
    );
    ensure!(
        echoed_header(&echoed(&reply.text)?, "Authorization") == bearer(&key_a),
        "the upstream saw user A's secret: {}",
        reply.text
    );
    // the broker audit line carries the turn id (poll: logs flush asynchronously)
    let want = format!("turn={}", reply.turn_id);
    let mut seen = false;
    for _ in 0..15 {
        if deployment_logs("broker")?.lines().any(|l| {
            l.contains("decision=allowed")
                && l.contains(&want)
                && l.contains(&format!("pri={}", e.uid_a))
        }) {
            seen = true;
            break;
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    ensure!(seen, "no broker audit line with {want}");
    Ok(())
}

#[test]
fn an_unkeyed_user_is_told_to_key_it_and_no_broker_call_carries_their_turn() -> Result<()> {
    let _e = env()?;
    let reply = call(&unique("conv-ucr-b"), WHO_B, "direct")?;
    ensure!(
        reply.text.contains(&format!("/secret {TMPL}")),
        "{}",
        reply.text
    );
    ensure!(
        !reply.text.contains("user_service status="),
        "no capability request was made"
    );
    ensure!(!reply.turn_id.is_empty(), "B's reply carries a turn id");
    std::thread::sleep(Duration::from_secs(3));
    ensure!(
        !deployment_logs("broker")?.contains(&format!("turn={}", reply.turn_id)),
        "the broker never saw B's turn"
    );
    Ok(())
}

/// A scheduled turn is never DIRECT, so it is refused a per-user credential by the coordinator (the device channel itself refuses
/// group conversations before any turn, so a group turn cannot reach this rule). Control: the same call made interactively works.
#[test]
fn a_scheduled_turn_as_the_keyed_user_is_refused_before_any_request() -> Result<()> {
    let _e = env()?;
    let conv = unique("conv-ucr-sched");
    let key = unique("sk-ucr-a");
    let stored = say_kind(WHO_A, &conv, "direct", &format!("/secret {TMPL} {key}"))?;
    ensure!(stored.text.contains("Stored your key"), "{}", stored.text);
    let live = call(&conv, WHO_A, "direct")?; // control: keyed and direct works
    ensure!(
        live.text.contains("user_service status=200"),
        "control: {}",
        live.text
    );

    let payload = format!("CALL_TOOL:{CAP}__user_service:{{}}");
    let at = (chrono::Utc::now() + chrono::Duration::seconds(8)).to_rfc3339();
    let created = say_kind(
        WHO_A,
        &conv,
        "direct",
        &format!(
            "CALL_TOOL:kubeclaw/schedule_turn:{}",
            json!({"payload": payload, "at": at})
        ),
    )?;
    let schedule_id = first_json_object(&created.text)
        .ok()
        .and_then(|v| v["schedule_id"].as_str().map(str::to_string))
        .with_context(|| format!("no schedule_id in: {}", created.text))?;
    let dev = device_env();
    let after = dev.vehicle.last_seq()?;
    let fired = dev
        .vehicle
        .wait_reply(&conv, after, Duration::from_secs(180));
    let _ = psql_scalar(&format!("DELETE FROM schedule WHERE id = '{schedule_id}'"));
    let fired = fired?;
    ensure!(
        fired
            .text
            .contains(&format!("{TMPL} needs a direct conversation")),
        "a scheduled turn must be refused a per-user credential: {}",
        fired.text
    );
    ensure!(
        !fired.text.contains("user_service status="),
        "{}",
        fired.text
    );
    ensure!(!fired.text.contains(&key), "the key must not appear");
    // no broker /s/ audit line carries the scheduled turn
    std::thread::sleep(Duration::from_secs(3));
    ensure!(
        !fired.turn_id.is_empty()
            && !deployment_logs("broker")?.contains(&format!("turn={}", fired.turn_id)),
        "the broker never saw the scheduled turn"
    );
    Ok(())
}

#[test]
fn the_deployed_coordinator_refuses_seventeen_distinct_user_credentials_and_an_invalid_name(
) -> Result<()> {
    let _e = env()?;
    let names: Vec<String> = (0..17).map(|i| format!("ucr-{i}")).collect();
    let f = tmp_json(
        "seventeen",
        &external_manifest(&names.iter().map(String::as_str).collect::<Vec<_>>()),
    );
    let (ok, _, err) = admin_run(
        &[
            "registry",
            "put",
            "capability",
            "--file",
            f.to_str().unwrap(),
        ],
        None,
    )?;
    ensure!(
        !ok && err.contains("user_credentials") && err.contains("16"),
        "{err}"
    );
    let f = tmp_json("badname", &external_manifest(&["Bad_Name"]));
    let (ok, _, err) = admin_run(
        &[
            "registry",
            "put",
            "capability",
            "--file",
            f.to_str().unwrap(),
        ],
        None,
    )?;
    // The schema's item pattern now mirrors `valid_service_name` (#134), so the
    // refusal arrives from schema validation, naming the field (`user_credentials.0`) and
    // the pattern. The message is fixed text: it no longer echoes the rejected value.
    ensure!(
        !ok && err.contains("user_credentials.0") && err.contains("pattern"),
        "{err}"
    );
    Ok(())
}

// ---------- on_turn_pre carries the credentials (hook-extensions spec 4.5, 9) ----------

/// On drop (also on panic or an early error), deletes the schedules (and their invoke roles) created in `conv`.
struct SweepSchedules(String);
impl Drop for SweepSchedules {
    fn drop(&mut self) {
        let matching = format!(
            "SELECT id FROM schedule WHERE conversation_ref = '{}'",
            self.0
        );
        for sql in [
            format!(
                "DELETE FROM role WHERE EXISTS (SELECT 1 FROM ({matching}) m WHERE role.name LIKE 'schedule-invoke-' || m.id::text || '-%')"
            ),
            format!("DELETE FROM schedule WHERE conversation_ref = '{}'", self.0),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("SweepSchedules failed ({sql}): {e:#}");
            }
        }
    }
}

const ECHO_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";

fn echo_hook_manifest(user_credentials: &[&str]) -> Value {
    json!({"name": "echo", "image": format!("ghcr.io/kubeclaw/echo@sha256:{DIGEST}"), "endpoint": ECHO_ENDPOINT,
           "credentials": [], "user_credentials": user_credentials, "hooks": ["kubeclaw.on_turn_pre"]})
}

/// Puts the shared `echo` registration back, removes the grants this test added, on every exit.
struct RestoreEchoCredentials {
    original: Option<Option<Value>>,
}
impl RestoreEchoCredentials {
    fn snapshot() -> Self {
        let original = match admin_run(&["registry", "get", "capability", "--name", "echo"], None) {
            Ok((true, out, _)) => serde_json::from_str::<Value>(&out).ok().map(|mut v| {
                if let Some(o) = v.as_object_mut() {
                    o.remove("health");
                }
                Some(v)
            }),
            Ok((false, _, err)) if err.contains("not found:") => Some(None),
            _ => None,
        };
        RestoreEchoCredentials { original }
    }
}
impl Drop for RestoreEchoCredentials {
    fn drop(&mut self) {
        let _ = set_ceiling(&[], &["capability:echo"]);
        let _ = psql_scalar(&format!(
            "DELETE FROM role_permission WHERE resource = 'capability:echo' AND role_id IN (SELECT id FROM role WHERE name = '{ROLE}')"
        ));
        match &self.original {
            Some(Some(m)) => {
                let f = tmp_json("echo-restore", m);
                let _ = admin_run(
                    &[
                        "registry",
                        "put",
                        "capability",
                        "--file",
                        f.to_str().unwrap(),
                    ],
                    None,
                );
                let _ = std::fs::remove_file(&f);
            }
            Some(None) => {
                let _ = admin_run(
                    &["registry", "delete", "capability", "--name", "echo"],
                    None,
                );
            }
            None => eprintln!("RestoreEchoCredentials: the snapshot failed, echo is not restored"),
        }
    }
}

/// The JSON after echo's `on_turn_pre credentials: ` prefix in a reply, if the block is there.
fn credentials_block(text: &str) -> Option<Value> {
    const PREFIX: &str = "on_turn_pre credentials: ";
    let at = text.find(PREFIX)?;
    serde_json::Deserializer::from_str(&text[at + PREFIX.len()..])
        .into_iter::<Value>()
        .next()?
        .ok()
}

#[test]
fn an_on_turn_pre_hook_gets_the_header_and_user_services_on_a_direct_turn_and_neither_on_a_scheduled_one(
) -> Result<()> {
    let _e = env()?;
    ensure!(
        wait_for_deployment("capability-echo", Duration::from_secs(120)) == RolloutOutcome::Ready,
        "HARNESS_BROKEN: deployment/capability-echo never became Ready"
    );
    let _restore = RestoreEchoCredentials::snapshot();
    // echo, keyed with the same template as `external`, granted to the same two users and the device instance
    set_ceiling(&["capability:echo"], &[])?;
    psql_scalar(&format!(
        "INSERT INTO role_permission (role_id, verb, resource) SELECT id, 'invoke', 'capability:echo' FROM role WHERE name = '{ROLE}'"
    ))?;
    let file = tmp_json("echo-manifest", &echo_hook_manifest(&[TMPL]));
    let put = admin_ok(&[
        "registry",
        "put",
        "capability",
        "--file",
        file.to_str().unwrap(),
    ]);
    let _ = std::fs::remove_file(&file);
    put?;

    let conv = unique("conv-ucr-hook");
    let _sweep = SweepSchedules(conv.clone());
    let key = unique("sk-ucr-a");
    let stored = say_kind(WHO_A, &conv, "direct", &format!("/secret {TMPL} {key}"))?;
    ensure!(stored.text.contains("Stored your key"), "{}", stored.text);

    // DIRECT turn: the hook reports the header and exactly the services the token includes
    let direct = say_kind(WHO_A, &conv, "direct", "hello hook")?;
    let report = credentials_block(&direct.text)
        .with_context(|| format!("no credentials block in the direct reply: {}", direct.text))?;
    ensure!(report["header"] == "present", "{report}");
    ensure!(
        report["user_services"][TMPL]
            .as_str()
            .is_some_and(|u| u.contains("/s/")),
        "user_services names the template's broker URL: {report}"
    );
    ensure!(
        !direct.text.contains(&key) && !direct.text.contains("Bearer "),
        "neither the key nor a bearer value appears"
    );

    // SCHEDULED turn (never direct): the hook still ran, with no header and no user_services
    let payload = "hello scheduled hook";
    let at = (chrono::Utc::now() + chrono::Duration::seconds(8)).to_rfc3339();
    let created = say_kind(
        WHO_A,
        &conv,
        "direct",
        &format!(
            "CALL_TOOL:kubeclaw/schedule_turn:{}",
            json!({"payload": payload, "at": at})
        ),
    )?;
    ensure!(
        first_json_object(&created.text)
            .ok()
            .is_some_and(|v| v["schedule_id"].is_string()),
        "no schedule_id in: {}",
        created.text
    );
    let dev = device_env();
    let after = dev.vehicle.last_seq()?;
    let fired = dev
        .vehicle
        .wait_reply(&conv, after, Duration::from_secs(180))?;
    ensure!(
        fired.text.contains("on_turn_pre args:"),
        "positive control: echo's on_turn_pre ran for the scheduled turn: {}",
        fired.text
    );
    ensure!(
        credentials_block(&fired.text).is_none(),
        "a scheduled turn must not carry the credentials: {}",
        fired.text
    );
    Ok(())
}

/// Runs last (name order at --test-threads=1): the old per-test `Restore` work, once. Everything `Restore::drop` restored: backend
/// `file`, the policy PRESENT, the #118 ceiling grants (`set_ceiling(&[], CEILING)`), and `external` back to NO declaration.
/// It ends with a post-condition so a restore that silently failed fails the run instead of poisoning the next file.
#[test]
fn zz_restore_default_cluster() -> Result<()> {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    ensure_control_plane()?;
    let _ring = shared_ring();
    configured()?;
    let _dev = device_env();
    refresh_admin()?;
    sweep();
    ensure_backend("file")?;
    ensure_policy(true)?;
    set_ceiling(&[], CEILING)?;
    set_ceiling(&[], &["capability:echo"])?;
    let f = tmp_json("restore", &external_manifest(&[]));
    let (ok, out, err) = admin_run(&["registry", "put", "capability", "--file", f.to_str().unwrap()], None)?;
    let _ = std::fs::remove_file(&f);
    ensure!(ok, "putting `external` back to no declaration: {out} {err}");

    // post-conditions
    ensure!(support::current_backend()?.as_deref() == Some("file"), "post-condition: both deployments must run the file backend");
    ensure!(support::policy_present()?, "post-condition: the boundary policy ConfigMap must be present");
    let role: Value = serde_json::from_str(&admin_ok(&["role", "get", "attested-ceiling"])?)?;
    let granted: Vec<String> = role["permissions"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter(|p| p["verb"] == "invoke")
        .filter_map(|p| p["resource"].as_str().map(str::to_string))
        .collect();
    for g in CEILING.iter().chain(&["capability:echo"]) {
        ensure!(!granted.iter().any(|r| r == g), "post-condition: attested-ceiling still grants {g}");
    }
    for name in [CAP, "echo"] {
        let (ok, out, err) = admin_run(&["registry", "get", "capability", "--name", name], None)?;
        if !ok {
            ensure!(err.contains("not found:") && name == "echo", "post-condition: reading capability {name}: {err}");
            continue;
        }
        let m: Value = serde_json::from_str(&out)?;
        let uc = m["user_credentials"].as_array().map(|a| a.len()).unwrap_or(0);
        ensure!(uc == 0, "post-condition: capability {name} still declares {uc} user credential(s)");
    }
    Ok(())
}

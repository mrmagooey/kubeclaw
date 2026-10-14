// e2e/tests/secret_backends.rs
//
// External secret backends, dynamic services and per-user credentials (docs/specs/2026-10-10-v2-secret-backends.md §9.3).
// Requires the cluster from `bash e2e/build-images.sh --load kubeclaw-v2`, `bash e2e/secret-backends-up.sh pre`,
// `kubectl --context kubeclaw-v2 apply -k e2e/manifests` and `bash e2e/secret-backends-up.sh post` (cluster-up.sh does all four);
// `configured()` names the missing piece. Serial: `-- --test-threads=1` (the tests share the cluster, the backend and the policy).
mod support;

use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use kubeclaw_broker::token::{Claims, ServicePosition, SvcDescriptor, SvcSecret, TYP_BROKER};
use kubeclaw_broker::{CredentialId, KeyRing};
use serde_json::{json, Value};
use support::device::*;
use support::*;

const TOOL: &str = "http_request";
const WHO_A: &str = "e2e-user";
const USER_B: &str = "ssb-user-b";
const ACI_B: &str = "0b1c2d3e-5b5b-4000-8000-0000000000b2";
const WHO_B: &str = ACI_B;
const ACME: &str = "api.acme.test";
const ACME_PORT: u16 = 8443;
const SECRETS_NS: &str = "kubeclaw-secrets";
const EXTERNAL_NS: &str = "kubeclaw-secrets-external";
/// The 8444 listener reads its token from this header (a missing header is a 401 too, so every status below is asserted exactly).
/// Failure messages must not echo a key value (the tests' throwaway keys are `sk-...`, the shared/external ones fixed words): every
/// text that may carry one goes through here before it reaches an assertion message.
fn scrub(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(i) = rest.find("sk-") {
        out.push_str(&rest[..i]);
        out.push_str("<redacted>");
        let tail = &rest[i..];
        let end = tail
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
            .unwrap_or(tail.len());
        rest = &tail[end..];
    }
    out.push_str(rest);
    for fixed in ["shared-v1", "shared-v2", "ext-v1", "ext-v2", "ext-seed"] {
        out = out.replace(fixed, "<redacted>");
    }
    out
}

const INTERNAL_HEADER: &str = "x-kubeclaw-internal-token";
const POLICY_CM: &str = "kubeclaw-service-policy";
const POLICY_JSON: &str = r#"{"host_patterns":["*.acme.test"],"ports":[8443],"max_services_per_user":3,"allow_private_cidrs":["192.168.58.13/32"]}"#;
const ADMIN_USER: &str = "ssb-admin";
const ADMIN_PW: &str = "ssb-admin-pw-e2e";
/// The widest set a user could be granted; the per-user roles below decide who actually holds what.
const CEILING: &[&str] = &[
    "tool:http_request",
    "tool:kubeclaw/services_list",
    "tool:kubeclaw/service_add",
    "tool:kubeclaw/service_remove",
    "tool:kubeclaw/schedule_turn",
    "services:propose",
    "services:create_own",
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

// ---------- the shared environment ----------

struct Ssb {
    dev: &'static DeviceEnv,
    ring: &'static KeyRing,
    uid_a: String,
    uid_b: String,
}

impl Ssb {
    fn a(&self) -> Option<&str> {
        Some(self.uid_a.as_str())
    }
    fn b(&self) -> Option<&str> {
        Some(self.uid_b.as_str())
    }

    fn say_kind(&self, who: &str, conv: &str, kind: &str, text: &str) -> Result<Reply> {
        let mut reply = self.dev.say_full(who, conv, kind, text, "", &unique("m"))?;
        // A consumed `/secret` refusal is an End carrying an error code: the words are in `error_message`, not `text`.
        if reply.text.is_empty() {
            if let Some(m) = &reply.error_message {
                reply.text = m.clone();
            }
        }
        Ok(reply)
    }
    /// A DIRECT message.
    fn say(&self, who: &str, conv: &str, text: &str) -> Result<Reply> {
        self.say_kind(who, conv, "direct", text)
    }
    /// One model turn calling the `http_request` tool; returns the reply text (the tool result, or the refusal as a tool result).
    fn call(&self, who: &str, conv: &str, service: &str, mut args: Value) -> Result<String> {
        args["service"] = json!(service);
        Ok(self
            .say(who, conv, &format!("CALL_TOOL:{TOOL}:{args}"))?
            .text)
    }
    /// One model turn calling `kubeclaw/service_add`; the caller checks the database, not the text.
    fn add_service(
        &self,
        who: &str,
        conv: &str,
        name: &str,
        url: &str,
        auth: &str,
    ) -> Result<String> {
        let args = json!({"name": name, "url": url, "auth": auth});
        Ok(self
            .say(who, conv, &format!("CALL_TOOL:kubeclaw/service_add:{args}"))?
            .text)
    }
    /// `/secret <name>` (the preview, which must show where the key goes) then `/secret <name> <value>`.
    fn key_service(
        &self,
        who: &str,
        conv: &str,
        name: &str,
        host: &str,
        value: &str,
    ) -> Result<()> {
        let preview = self.say(who, conv, &format!("/secret {name}"))?;
        ensure!(
            preview
                .text
                .contains(&format!("https://{host}:{ACME_PORT}")),
            "the preview for {name} must name the destination: {}",
            scrub(&preview.text)
        );
        let stored = self.say(who, conv, &format!("/secret {name} {value}"))?;
        ensure!(
            stored.text.contains("Stored your key"),
            "storing the key for {name} failed: {}",
            scrub(&stored.text)
        );
        Ok(())
    }
    fn service_id(&self, owner: Option<&str>, name: &str) -> Result<String> {
        let id = psql_scalar(&format!(
            "SELECT id FROM service WHERE name = '{name}' AND {}",
            owner_cond(owner)
        ))?;
        ensure!(
            !id.is_empty(),
            "no service named {name} for owner {owner:?}"
        );
        Ok(id)
    }
    fn service_count(&self, uid: &str) -> Result<i64> {
        Ok(psql_scalar(&format!(
            "SELECT count(*) FROM service WHERE owner_user_id = '{uid}'"
        ))?
        .parse()?)
    }
    fn meta_version(&self, owner: Option<&str>, key: &str) -> Result<Option<i64>> {
        let v = psql_scalar(&format!(
            "SELECT version FROM secret_meta WHERE {} AND key = '{key}'",
            owner_cond(owner)
        ))?;
        if v.is_empty() {
            return Ok(None);
        }
        Ok(Some(
            v.parse()
                .with_context(|| format!("secret_meta.version {v:?}"))?,
        ))
    }
}

fn owner_cond(owner: Option<&str>) -> String {
    match owner {
        Some(u) => format!("owner_user_id = '{u}'"),
        None => "owner_user_id IS NULL".to_string(),
    }
}

fn user_id(username: &str) -> Result<String> {
    let id = psql_scalar(&format!(
        r#"SELECT id FROM "user" WHERE username = '{username}'"#
    ))?;
    ensure!(!id.is_empty(), "no user {username}");
    Ok(id)
}

fn service_status(id: &str) -> Result<String> {
    psql_scalar(&format!("SELECT status FROM service WHERE id = '{id}'"))
}

fn ssb() -> &'static Ssb {
    static S: OnceLock<Ssb> = OnceLock::new();
    S.get_or_init(|| setup().unwrap_or_else(|e| panic!("{e:#}")))
}

/// Fails fast, naming the command, when the cluster predates this change.
fn configured() -> Result<()> {
    let hint = "run `bash e2e/build-images.sh --load kubeclaw-v2 && bash e2e/secret-backends-up.sh pre && kubectl --context kubeclaw-v2 \
                apply -k e2e/manifests && bash e2e/secret-backends-up.sh post` (cluster-up.sh does all four)";
    kubectl(&["-n", NAMESPACE, "get", "deployment/vault", "-o", "name"]).map_err(|e| {
        anyhow::anyhow!("PRECONDITION: deployment/vault is missing ({e:#}): {hint}")
    })?;
    kubectl(&["get", "namespace", SECRETS_NS, EXTERNAL_NS, "-o", "name"]).map_err(|e| {
        anyhow::anyhow!("PRECONDITION: the secret namespaces are missing ({e:#}): {hint}")
    })?;
    vault(&["read", "-field=bound_service_account_names", "auth/kubernetes/role/kubeclaw-broker"])
        .map_err(|e| anyhow::anyhow!("PRECONDITION: Vault Kubernetes auth is not configured ({e:#}): `bash e2e/secret-backends-up.sh post`"))?;
    let up = std::process::Command::new("docker")
        .args(["inspect", "-f", "{{.State.Running}}", "acme-https-ext"])
        .output()
        .context("failed to spawn docker inspect")?;
    ensure!(
        String::from_utf8_lossy(&up.stdout).trim() == "true",
        "PRECONDITION: the acme-https-ext fixture container is not running: `bash e2e/secret-backends-up.sh pre`"
    );
    Ok(())
}

fn setup() -> Result<Ssb> {
    let ring = shared_ring();
    configured()?;
    let dev = device_env();
    refresh_admin()?;
    // The coordinator must serve the new routes (an old image would answer 404).
    admin_ok(&["secret", "ls"]).context(
        "PRECONDITION: the coordinator does not serve /admin/secrets; rebuild and restart it",
    )?;

    // A second user, linked to a second native identity on the same attested instance.
    let _ = admin_run(&["user", "create", "--username", USER_B], None)?; // 409 on a re-run is fine
    let uid_a = user_id(DEVICE_USER)?;
    let uid_b = user_id(USER_B)?;
    let provider = format!("channel:{DEVICE_INSTANCE}");
    let _ = admin_run(
        &[
            "unlink-identity",
            "--provider",
            &provider,
            "--subject",
            ACI_B,
        ],
        None,
    )?;
    let (ok, _, err) = admin_run(
        &[
            "link-identity",
            "--provider",
            &provider,
            "--subject",
            ACI_B,
            "--username",
            USER_B,
        ],
        None,
    )?;
    ensure!(ok, "linking {ACI_B} to {USER_B} failed: {err}");
    psql_scalar(&format!(
        "INSERT INTO quota_bucket (principal, kind, tokens, capacity, refill_per_second, updated_at) \
         VALUES ('{uid_b}', 'llm_turn', 1000, 1000, 10, now()) \
         ON CONFLICT (principal, kind) WHERE channel_instance_id IS NULL \
         DO UPDATE SET tokens = 1000, capacity = 1000, refill_per_second = 10, updated_at = now()"
    ))?;

    register_tool()?;
    set_ceiling_role(dev, "attested-ceiling", CEILING, &[])?;
    let s = Ssb {
        dev,
        ring,
        uid_a,
        uid_b,
    };
    sweep(&s);
    Ok(s)
}

/// Registers `http_request` through the real registry route, pinned by the digest the registry addon holds (D-d).
fn register_tool() -> Result<()> {
    let image = resolve_registry_digest_ref_for("tool-http-request", "e2e")
        .context("resolving the registry digest of tool-http-request (run `bash e2e/secret-backends-up.sh pre`)")?;
    let manifest = json!({
        "name": TOOL,
        "image": image,
        "description": "Sends one HTTPS request to a service the user has added (or an operator template). Pass the service name.",
        "args_json_schema": {
            "type": "object",
            "properties": {
                "service": {"type": "string"},
                "method": {"type": "string", "enum": ["GET", "POST", "PUT", "PATCH", "DELETE"]},
                "path": {"type": "string"},
                "headers": {"type": "object", "additionalProperties": {"type": "string"}},
                "body": {}
            },
            "required": ["service"],
            "additionalProperties": false
        },
        "credentials": [],
        "resources": {},
        "timeout_seconds": 30,
        "needs_workspace": false,
        "user_services": true
    });
    let path =
        std::env::temp_dir().join(format!("kubeclaw-e2e-ssb-tool-{}.json", std::process::id()));
    std::fs::write(&path, manifest.to_string())?;
    let (ok, _, err) = admin_run(
        &["registry", "put", "tool", "--file", path.to_str().unwrap()],
        None,
    )?;
    let _ = std::fs::remove_file(&path);
    ensure!(ok, "registry put tool {TOOL} failed: {err}");
    Ok(())
}

// ---------- modes (grants) ----------

#[derive(Clone, Copy)]
enum Mode {
    A,
    B,
    C,
}

/// Replaces the user's `ssb-role-<who>` role: the tools plus the `services:*` grant that defines the mode. Bound to the user AND the
/// vehicle's channel instance (both halves of the intersection `authorize()` requires).
fn set_mode(user_id: &str, who: &str, mode: Mode) -> Result<()> {
    let mut resources = vec![
        "tool:http_request",
        "tool:kubeclaw/services_list",
        "tool:kubeclaw/service_add",
        "tool:kubeclaw/service_remove",
        "tool:kubeclaw/schedule_turn",
    ];
    match mode {
        Mode::A => {}
        Mode::B => resources.push("services:propose"),
        Mode::C => resources.push("services:create_own"),
    }
    let role = format!("ssb-role-{who}");
    psql_scalar(&format!("DELETE FROM role WHERE name = '{role}'"))?;
    psql_scalar(&format!("INSERT INTO role (name) VALUES ('{role}')"))?;
    for r in resources {
        psql_scalar(&format!(
            "INSERT INTO role_permission (role_id, verb, resource) SELECT id, 'invoke', '{r}' FROM role WHERE name = '{role}'"
        ))?;
    }
    psql_scalar(&format!(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) SELECT id, 'user', '{user_id}' FROM role WHERE name = '{role}'"
    ))?;
    psql_scalar(&format!(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) SELECT id, 'channel_instance', '{DEVICE_INSTANCE}' FROM role WHERE name = '{role}'"
    ))?;
    Ok(())
}

// ---------- cleanup ----------

/// Removes everything this suite creates: the users' services (backend first, through the real route), operator `ssb-*` services and
/// secrets. Falls back to SQL for anything the routes could not remove (e2e cluster only).
fn sweep(s: &Ssb) {
    let ids = psql_scalar(&format!(
        "SELECT id FROM service WHERE owner_user_id IN ('{}','{}') OR name LIKE 'ssb-%'",
        s.uid_a, s.uid_b
    ))
    .unwrap_or_default();
    for id in ids.lines().filter(|l| !l.is_empty()) {
        let _ = admin_run(&["service", "rm", id], None);
    }
    let names =
        psql_scalar("SELECT key FROM secret_meta WHERE owner_user_id IS NULL AND key LIKE 'ssb-%'")
            .unwrap_or_default();
    for n in names.lines().filter(|l| !l.is_empty()) {
        let _ = admin_run(&["secret", "rm", n], None);
    }
    for sql in [
        format!(
            "DELETE FROM service WHERE owner_user_id IN ('{}','{}') OR name LIKE 'ssb-%'",
            s.uid_a, s.uid_b
        ),
        "DELETE FROM secret_meta WHERE key LIKE 'ssb-%'".to_string(),
        format!(
            "DELETE FROM secret_meta WHERE owner_user_id IN ('{}','{}')",
            s.uid_a, s.uid_b
        ),
    ] {
        let _ = psql_scalar(&sql);
    }
}

/// Created by `prep`: on drop (also on panic) sweeps the suite's leftovers, then puts the cluster back to what every other suite
/// expects: backend `file` on BOTH deployments and the policy ConfigMap present.
struct RestoreCluster(&'static Ssb);
impl Drop for RestoreCluster {
    fn drop(&mut self) {
        sweep(self.0);
        if let Err(e) = ensure_backend("file").and_then(|()| ensure_policy(self.0, true)) {
            eprintln!("RESTORE FAILED (the cluster may be left on a non-default backend or without the policy): {e:#}");
        }
    }
}

// ---------- backend and policy switches ----------

fn backend_of(deployment: &str) -> Result<String> {
    Ok(kubectl(&[
        "-n",
        NAMESPACE,
        "get",
        &format!("deployment/{deployment}"),
        "-o",
        r#"jsonpath={.spec.template.spec.containers[0].env[?(@.name=="KUBECLAW_SECRET_BACKEND")].value}"#,
    ])?
    .trim()
    .to_string())
}

/// The backend BOTH deployments run, or `None` when they disagree (a half-finished flip): the caller then re-applies.
fn current_backend() -> Result<Option<String>> {
    let (broker, coordinator) = (backend_of("broker")?, backend_of("coordinator")?);
    Ok((broker == coordinator).then_some(broker))
}

fn ensure_backend(name: &str) -> Result<()> {
    if current_backend()?.as_deref() == Some(name) {
        return Ok(());
    }
    // BOTH sides: the coordinator reads the backend only to refuse external references the broker could not read.
    for d in ["broker", "coordinator"] {
        kubectl(&[
            "-n",
            NAMESPACE,
            "set",
            "env",
            &format!("deployment/{d}"),
            &format!("KUBECLAW_SECRET_BACKEND={name}"),
        ])?;
    }
    for d in ["broker", "coordinator"] {
        wait_for_rollout_stable(
            d,
            &format!("app={d}"),
            Duration::from_secs(180),
            Duration::from_secs(90),
        )
        .with_context(|| format!("switching {d} to the {name} backend"))?;
    }
    // A coordinator restart kills the admin port-forward and detaches the vehicle until it reconnects.
    refresh_admin()?;
    await_vehicle(ssb())
}

fn policy_present() -> Result<bool> {
    Ok(!kubectl(&[
        "-n",
        NAMESPACE,
        "get",
        "configmap",
        POLICY_CM,
        "--ignore-not-found",
        "-o",
        "name",
    ])?
    .trim()
    .is_empty())
}

/// The policy file is read at start: creating or deleting the ConfigMap takes effect after both processes restart.
fn ensure_policy(s: &Ssb, present: bool) -> Result<()> {
    if policy_present()? == present {
        return Ok(());
    }
    if present {
        let yaml = format!(
            "apiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: {POLICY_CM}\ndata:\n  policy.json: |\n    {POLICY_JSON}\n"
        );
        kubectl_apply_in(NAMESPACE, &yaml)?;
    } else {
        kubectl(&["-n", NAMESPACE, "delete", "configmap", POLICY_CM])?;
    }
    for d in ["coordinator", "broker"] {
        restart_deployment_and_wait_stable(d, &format!("app={d}"))?;
    }
    // A coordinator restart kills the admin port-forward and detaches the vehicle until it reconnects.
    refresh_admin()?;
    await_vehicle(s)
}

fn await_vehicle(s: &Ssb) -> Result<()> {
    for _ in 0..18 {
        let conv = unique("conv-ssb-warm");
        let after = s.dev.vehicle.last_seq()?;
        let _ = s.dev.vehicle.post_inbound(&json!({
            "native_identity": WHO_A, "conversation_ref": conv, "text": "warm-up", "kind": "direct", "message_id": unique("w")
        }));
        if s.dev
            .vehicle
            .wait_reply(&conv, after, Duration::from_secs(10))
            .is_ok()
        {
            return Ok(());
        }
    }
    bail!("the device vehicle never re-attached to the coordinator after its restart")
}

/// Every test starts here: policy present, the named backend selected, the suite's leftovers swept.
fn prep(backend: &str) -> Result<(&'static Ssb, RestoreCluster)> {
    let s = ssb();
    ensure_policy(s, true)?;
    ensure_backend(backend)?;
    sweep(s);
    Ok((s, RestoreCluster(s)))
}

// ---------- backend-specific access (out-of-band, as an operator or an attacker with backend access would) ----------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Backend {
    Kubernetes,
    Vault,
}

fn vault(args: &[&str]) -> Result<String> {
    let mut full = vec![
        "-n",
        NAMESPACE,
        "exec",
        "deploy/vault",
        "--",
        "env",
        "VAULT_ADDR=http://127.0.0.1:8200",
        "VAULT_TOKEN=e2e-root",
        "vault",
    ];
    full.extend_from_slice(args);
    Ok(kubectl(&full)?.trim().to_string())
}

impl Backend {
    fn name(self) -> &'static str {
        match self {
            Backend::Kubernetes => "kubernetes",
            Backend::Vault => "vault",
        }
    }

    /// The managed Kubernetes Secret object of a user's key: found by the owner label (this suite keeps one key per user at a time).
    fn k8s_user_object(uid: &str) -> Result<String> {
        let out = kubectl(&[
            "get",
            "secrets",
            "-n",
            SECRETS_NS,
            "-l",
            &format!("kubeclaw.io/secret-owner={uid}"),
            "-o",
            "name",
        ])?;
        let name = out.lines().next().unwrap_or_default().trim().to_string();
        ensure!(
            !name.is_empty(),
            "no managed Secret labelled for owner {uid}"
        );
        Ok(name)
    }

    fn user_object_exists(self, uid: &str, svc_id: &str) -> Result<bool> {
        match self {
            Backend::Kubernetes => Ok(Self::k8s_user_object(uid).is_ok()),
            Backend::Vault => Ok(vault(&[
                "kv",
                "get",
                "-mount=secret",
                &format!("kubeclaw/users/{uid}/{svc_id}"),
            ])
            .is_ok()),
        }
    }

    /// Rewrites the stored host binding behind KubeClaw's back (P3's out-of-band edit).
    fn tamper_host(self, uid: &str, svc_id: &str, host: &str) -> Result<()> {
        match self {
            Backend::Kubernetes => {
                let name = Self::k8s_user_object(uid)?;
                let patch = format!(r#"{{"stringData":{{"host":"{host}"}}}}"#);
                kubectl(&[
                    "patch", &name, "-n", SECRETS_NS, "--type", "merge", "-p", &patch,
                ])?;
            }
            Backend::Vault => {
                vault(&[
                    "kv",
                    "patch",
                    "-mount=secret",
                    &format!("kubeclaw/users/{uid}/{svc_id}"),
                    &format!("host={host}"),
                ])?;
            }
        }
        Ok(())
    }

    fn delete_user_object(self, uid: &str, svc_id: &str) -> Result<()> {
        match self {
            Backend::Kubernetes => {
                let name = Self::k8s_user_object(uid)?;
                kubectl(&["delete", &name, "-n", SECRETS_NS])?;
            }
            Backend::Vault => {
                vault(&[
                    "kv",
                    "metadata",
                    "delete",
                    "-mount=secret",
                    &format!("kubeclaw/users/{uid}/{svc_id}"),
                ])?;
            }
        }
        Ok(())
    }

    /// The external value someone else owns (KubeClaw only ever reads it).
    fn create_external(self, value: &str) -> Result<()> {
        match self {
            Backend::Kubernetes => {
                kubectl(&[
                    "-n",
                    EXTERNAL_NS,
                    "delete",
                    "secret",
                    "ext-acme",
                    "--ignore-not-found",
                ])?;
                kubectl(&[
                    "-n",
                    EXTERNAL_NS,
                    "create",
                    "secret",
                    "generic",
                    "ext-acme",
                    &format!("--from-literal=token={value}"),
                ])?;
            }
            Backend::Vault => {
                vault(&[
                    "kv",
                    "put",
                    "-mount=secret",
                    "ext/acme-shared",
                    &format!("token={value}"),
                ])?;
            }
        }
        Ok(())
    }

    fn read_external(self) -> Result<String> {
        match self {
            Backend::Kubernetes => Ok(kubectl(&[
                "-n",
                EXTERNAL_NS,
                "get",
                "secret",
                "ext-acme",
                "-o",
                "go-template={{.data.token | base64decode}}",
            ])?
            .trim()
            .to_string()),
            Backend::Vault => vault(&[
                "kv",
                "get",
                "-mount=secret",
                "-field=token",
                "ext/acme-shared",
            ]),
        }
    }

    fn external_ref(self) -> &'static str {
        match self {
            Backend::Kubernetes => "k8s:ext-acme#token",
            Backend::Vault => "vault:secret/ext/acme-shared#token",
        }
    }
}

// ---------- the echo, the fake model and the broker ----------

/// The echo fixture's JSON out of a tool-result reply ("tool result received: {...}").
fn echoed(text: &str) -> Result<Value> {
    first_json_object(text).with_context(|| format!("no JSON object in the tool result: {text}"))
}

fn echoed_header(v: &Value, name: &str) -> Option<String> {
    v["headers"][name][0].as_str().map(str::to_string)
}

fn bearer(key: &str) -> Option<String> {
    Some(format!("Bearer {key}"))
}

fn llm_call_count() -> Result<usize> {
    let pf = PortForward::start("fake-llm", 8080)?;
    Ok(fake_llm_call_list(pf.local_port)?.len())
}

fn forged_get(
    port: u16,
    token: &str,
    svc_id: &str,
    path: &str,
    extra: &[(&str, &str)],
) -> Result<(u16, String)> {
    let client = reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .build()?;
    let mut rb = client
        .get(format!("http://127.0.0.1:{port}/s/{svc_id}{path}"))
        .header("x-kubeclaw-token", token);
    for (k, v) in extra {
        rb = rb.header(*k, *v);
    }
    let resp = rb
        .send()
        .context("GET /s/<uuid> through the broker port-forward")?;
    let status = resp.status().as_u16();
    Ok((status, resp.text().unwrap_or_default()))
}

/// The one place that signs a token naming arbitrary descriptors. Unchecked on purpose: the real mint refuses a descriptor
/// owned by anyone but the token's principal (P4, first half), and this suite must also exercise the broker's own re-check
/// of that rule with a token the coordinator would never produce.
fn forge_token(s: &Ssb, pri: &str, svc: Vec<SvcDescriptor>) -> Result<String> {
    let exp = chrono::Utc::now().timestamp() + 120;
    let svc_exp = if svc.is_empty() { 0 } else { exp };
    forge_token_expiring(s, pri, svc, exp, svc_exp)
}

/// `forge_token` with the token's `exp` and the descriptors' `svc_exp` stated (unix seconds).
fn forge_token_expiring(
    s: &Ssb,
    pri: &str,
    svc: Vec<SvcDescriptor>,
    exp: i64,
    svc_exp: i64,
) -> Result<String> {
    s.ring.sign_claims_unchecked_for_tests(&Claims {
        sub: pri.to_string(),
        workload: "ssb-forged-workload".to_string(),
        creds: vec![],
        exp,
        typ: TYP_BROKER.to_string(),
        pri: pri.to_string(),
        svc_exp,
        svc,
    })
}

fn user_descriptor(owner: &str, svc_id: &str, host: &str) -> SvcDescriptor {
    SvcDescriptor {
        id: svc_id.parse().unwrap(),
        owner: Some(owner.parse().unwrap()),
        host: host.to_string(),
        port: ACME_PORT,
        path_prefix: String::new(),
        position: ServicePosition::Bearer,
        secret: SvcSecret::Managed {
            key: svc_id.to_string(),
        },
        template: false,
    }
}

fn operator_descriptor(svc_id: &str, secret: SvcSecret) -> SvcDescriptor {
    SvcDescriptor {
        id: svc_id.parse().unwrap(),
        owner: None,
        host: ACME.to_string(),
        port: ACME_PORT,
        path_prefix: String::new(),
        position: ServicePosition::Bearer,
        secret,
        template: false,
    }
}

// =====================================================================================================================
// tests
// =====================================================================================================================

/// Mode A (no `services:*` grant) cannot add a service; the same call with `services:create_own` (mode C) creates an ACTIVE one;
/// the boundary (host pattern, port, scheme, userinfo, IP literal, duplicate and bad names, forbidden header names) and
/// `max_services_per_user` hold.
#[test]
fn mode_a_refuses_and_mode_c_accepts_inside_the_boundary() -> Result<()> {
    let (s, _g) = prep("kubernetes")?;
    let conv = unique("conv-modes");
    let url = acme_url();
    let uid = s.uid_a.clone();

    set_mode(&uid, "a", Mode::A)?;
    s.add_service(WHO_A, &conv, "modea", &url, "bearer")?;
    ensure!(
        s.service_count(&uid)? == 0,
        "mode A must not create a service"
    );

    set_mode(&uid, "a", Mode::C)?;
    let reply = s.add_service(WHO_A, &conv, "modea", &url, "bearer")?;
    ensure!(
        s.service_count(&uid)? == 1,
        "mode C must create the service (control for mode A): {reply}"
    );
    let row = psql_scalar(&format!(
        "SELECT status || '|' || host || '|' || port || '|' || scope || '|' || (position->>'type') FROM service WHERE owner_user_id = '{uid}' AND name = 'modea'"
    ))?;
    ensure!(
        row == format!("active|{ACME}|{ACME_PORT}|per_user|bearer"),
        "unexpected row: {row}"
    );

    let refusals: [(&str, &str, &str); 8] = [
        ("evil", "https://evil.example.com:8443", "bearer"),
        ("badport", "https://api.acme.test:443", "bearer"),
        ("plain", "http://api.acme.test:8443", "bearer"),
        ("userinfo", "https://user:pw@api.acme.test:8443", "bearer"),
        ("iplit", "https://192.168.58.13:8443", "bearer"),
        ("modea", "https://api.acme.test:8443", "bearer"),
        ("Bad_Name", "https://api.acme.test:8443", "bearer"),
        ("hostauth", "https://api.acme.test:8443", "header:Host"),
    ];
    for (name, bad_url, auth) in refusals {
        s.add_service(WHO_A, &conv, name, bad_url, auth)?;
        ensure!(
            s.service_count(&uid)? == 1,
            "{name} ({bad_url}, {auth}) must be refused, but a service was created"
        );
    }

    s.add_service(WHO_A, &conv, "modeb", &url, "header:X-Api-Key")?;
    s.add_service(WHO_A, &conv, "modec", &url, "basic:svcuser")?;
    ensure!(
        s.service_count(&uid)? == 3,
        "two valid positions must be accepted (control for the refusals above)"
    );
    let pos = psql_scalar(&format!("SELECT (position->>'type') || ':' || coalesce(position->>'name', position->>'username') FROM service WHERE owner_user_id = '{uid}' AND name = 'modeb'"))?;
    ensure!(pos == "header:X-Api-Key", "stored position {pos}");

    s.add_service(WHO_A, &conv, "moded", &url, "bearer")?;
    ensure!(
        s.service_count(&uid)? == 3,
        "max_services_per_user (3) must hold"
    );
    Ok(())
}

/// Mode B: pending, keyable before approval, not usable until approved; approval delivers ONE notice to the proposing conversation
/// and makes it usable; a rejected service is never usable.
#[test]
fn mode_b_is_pending_until_approved_then_notified_and_usable() -> Result<()> {
    let (s, _g) = prep("kubernetes")?;
    set_mode(&s.uid_a, "a", Mode::B)?;
    let conv = unique("conv-modeb");
    s.add_service(WHO_A, &conv, "pendingsvc", &acme_url(), "bearer")?;
    let id = s.service_id(s.a(), "pendingsvc")?;
    ensure!(
        service_status(&id)? == "pending",
        "mode B creates a pending service"
    );

    let key = unique("sk-pending");
    s.key_service(WHO_A, &conv, "pendingsvc", ACME, &key)?;
    let before = s.call(WHO_A, &conv, "pendingsvc", json!({"path": "/headers"}))?;
    ensure!(
        before.contains("approval") && !before.contains(&key),
        "a pending service must not dispatch: {}",
        scrub(&before)
    );

    let seq = s.dev.vehicle.last_seq()?;
    admin_ok(&["service", "approve", &id])?;
    ensure!(service_status(&id)? == "active", "approve makes it active");
    let notice = s
        .dev
        .vehicle
        .wait_reply(&conv, seq, Duration::from_secs(90))?;
    ensure!(
        notice.text.contains("pendingsvc") && notice.text.to_lowercase().contains("approved"),
        "the origin conversation gets the approval notice: {}",
        scrub(&notice.text)
    );
    let after = s.call(WHO_A, &conv, "pendingsvc", json!({"path": "/headers"}))?;
    ensure!(
        echoed_header(&echoed(&after)?, "Authorization") == bearer(&key),
        "usable once approved: {}",
        scrub(&after)
    );

    s.add_service(WHO_A, &conv, "rejectedsvc", &acme_url(), "bearer")?;
    let rid = s.service_id(s.a(), "rejectedsvc")?;
    admin_ok(&["service", "reject", &rid])?;
    ensure!(service_status(&rid)? == "rejected", "reject is terminal");
    let r = s.call(WHO_A, &conv, "rejectedsvc", json!({"path": "/headers"}))?;
    ensure!(
        r.contains("not available"),
        "a rejected service is not available: {r}"
    );
    Ok(())
}

/// The core flow on one backend (spec §9.3: "one run per backend"): preview gate, store, stamping, header replacement, no redirect
/// following, P1 absence, rotation, binding mismatch, a deleted backend object, delete cascade, then the operator side: shared managed
/// set/rotate and an external reference (read-only).
fn core_flow(backend: Backend) -> Result<()> {
    let (s, _g) = prep(backend.name())?;
    set_mode(&s.uid_a, "a", Mode::C)?;
    let conv = unique("conv-core");
    let name = "corea";
    s.add_service(WHO_A, &conv, name, &acme_url(), "bearer")?;
    let id = s.service_id(s.a(), name)?;
    let llm_before = llm_call_count()?;

    // 1. P2: a paste with no preview is refused and stores nothing.
    let v1 = unique("sk-core-v1");
    let refused = s.say(WHO_A, &conv, &format!("/secret {name} {v1}"))?;
    ensure!(
        refused.text.contains("Not stored"),
        "a paste without a preview must be refused: {}",
        scrub(&refused.text)
    );
    ensure!(
        s.meta_version(s.a(), &id)?.is_none() && !backend.user_object_exists(&s.uid_a, &id)?,
        "nothing may be stored"
    );

    // 2. The preview names the destination and the registrable domain, and stores nothing.
    let preview = s.say(WHO_A, &conv, &format!("/secret {name}"))?;
    ensure!(
        preview
            .text
            .contains(&format!("https://{ACME}:{ACME_PORT}"))
            && preview.text.contains("Domain: **acme.test**"),
        "preview: {}",
        scrub(&preview.text)
    );
    ensure!(
        s.meta_version(s.a(), &id)?.is_none(),
        "a preview stores nothing"
    );

    // 3. Store.
    let stored = s.say(WHO_A, &conv, &format!("/secret {name} {v1}"))?;
    ensure!(
        stored.text.contains("Stored your key") && !stored.text.contains(&v1),
        "store reply: {}",
        scrub(&stored.text)
    );
    let ver1 = s
        .meta_version(s.a(), &id)?
        .context("secret_meta row after the store")?;
    ensure!(
        backend.user_object_exists(&s.uid_a, &id)?,
        "the {} backend must hold the key",
        backend.name()
    );

    // 4. P1: no model turn ran, and the value is in no database row and no log.
    ensure!(
        llm_call_count()? == llm_before,
        "a /secret exchange must not start a model turn"
    );
    assert_absent_from_postgres(&v1)?;
    assert_absent_from_logs(&v1, &["coordinator", "broker"])?;

    // 5. The tool call is stamped with the key; client Authorization/Host are replaced; a redirect is not followed.
    let text = s.call(WHO_A, &conv, name, json!({"path": "/headers"}))?;
    ensure!(
        echoed_header(&echoed(&text)?, "Authorization") == bearer(&v1),
        "stamped key: {}",
        scrub(&text)
    );
    let text = s.call(WHO_A, &conv, name, json!({"path": "/headers", "headers": {"Authorization": "Bearer attacker", "Host": "evil.example"}}))?;
    let v = echoed(&text)?;
    ensure!(
        echoed_header(&v, "Authorization") == bearer(&v1) && !text.contains("attacker"),
        "client Authorization must be replaced: {}",
        scrub(&text)
    );
    ensure!(
        echoed_header(&v, "Host") == Some(format!("{ACME}:{ACME_PORT}")),
        "client Host must be replaced: {}",
        scrub(&text)
    );
    let text = s.call(
        WHO_A,
        &conv,
        name,
        json!({"path": "/redirect-to?url=https%3A%2F%2Fapi.acme.test%3A8443%2Fheaders&status_code=302"}),
    )?;
    ensure!(
        text.contains("302") && !text.contains(&v1),
        "a redirect must be returned unchanged, never followed with the key: {}",
        scrub(&text)
    );

    // 6. Rotation: another preview + store; the version rises; the new value is used and the old one is not.
    let v2 = unique("sk-core-v2");
    s.say(WHO_A, &conv, &format!("/secret {name}"))?;
    let rotated = s.say(WHO_A, &conv, &format!("/secret {name} {v2}"))?;
    ensure!(
        rotated.text.contains("Stored your key"),
        "rotation: {}",
        scrub(&rotated.text)
    );
    let ver2 = s
        .meta_version(s.a(), &id)?
        .context("secret_meta row after rotation")?;
    ensure!(
        ver2 > ver1,
        "the version must rise on rotation ({ver1} -> {ver2})"
    );
    let text = s.call(WHO_A, &conv, name, json!({"path": "/headers"}))?;
    ensure!(
        echoed_header(&echoed(&text)?, "Authorization") == bearer(&v2) && !text.contains(&v1),
        "rotated key: {}",
        scrub(&text)
    );

    // 7. P3: an out-of-band edit of the stored binding is refused (per-user values are never cached); re-sending recovers.
    backend.tamper_host(&s.uid_a, &id, "other.acme.test")?;
    let text = s.call(WHO_A, &conv, name, json!({"path": "/headers"}))?;
    ensure!(
        text.contains("no longer matches") && !text.contains(&v2),
        "binding mismatch must be refused: {}",
        scrub(&text)
    );
    let v3 = unique("sk-core-v3");
    s.key_service(WHO_A, &conv, name, ACME, &v3)?;
    let text = s.call(WHO_A, &conv, name, json!({"path": "/headers"}))?;
    ensure!(
        echoed_header(&echoed(&text)?, "Authorization") == bearer(&v3),
        "recovered after re-sending: {}",
        scrub(&text)
    );

    // 8. A key deleted out of band is reported as missing; re-sending recovers.
    backend.delete_user_object(&s.uid_a, &id)?;
    let text = s.call(WHO_A, &conv, name, json!({"path": "/headers"}))?;
    ensure!(
        text.contains("missing") && !text.contains(&v3),
        "a deleted key must read as missing: {}",
        scrub(&text)
    );
    let v4 = unique("sk-core-v4");
    s.key_service(WHO_A, &conv, name, ACME, &v4)?;

    // 9. Deleting the service removes the key from the backend and the rows (backend first, then Postgres).
    admin_ok(&["service", "rm", &id])?;
    ensure!(
        s.meta_version(s.a(), &id)?.is_none(),
        "secret_meta row must be gone"
    );
    ensure!(
        !backend.user_object_exists(&s.uid_a, &id)?,
        "the backend object must be gone"
    );
    ensure!(
        psql_scalar(&format!("SELECT count(*) FROM service WHERE id = '{id}'"))? == "0",
        "service row must be gone"
    );

    if backend == Backend::Vault {
        assert_vault_kubernetes_auth_login()?;
    }
    shared_and_external(s, backend)
}

/// The broker reached Vault with a REAL Kubernetes-auth login (not a static token): Vault holds a live token minted by
/// `auth/kubernetes/login` for role `kubeclaw-broker` and the `broker` ServiceAccount. Non-vacuous: the dev server's own root token
/// (path `auth/token/create`) is listed alongside and must not be what satisfies the check.
fn assert_vault_kubernetes_auth_login() -> Result<()> {
    let accessors: Vec<String> =
        serde_json::from_str(&vault(&["list", "-format=json", "auth/token/accessors"])?)
            .context("parsing the Vault token accessor list")?;
    ensure!(
        !accessors.is_empty(),
        "Vault lists no tokens at all; the login check would be vacuous"
    );
    for a in &accessors {
        let looked: Value = serde_json::from_str(&vault(&[
            "token",
            "lookup",
            "-format=json",
            "-accessor",
            a,
        ])?)?;
        let d = &looked["data"];
        if d["path"] == "auth/kubernetes/login"
            && d["meta"]["role"] == "kubeclaw-broker"
            && d["meta"]["service_account_name"] == "broker"
        {
            return Ok(());
        }
    }
    bail!("no Vault token came from auth/kubernetes/login for role kubeclaw-broker / ServiceAccount broker ({} tokens)", accessors.len())
}

/// Operator side: a shared managed secret (set, rotate: version bump, the new value used at once) and an external reference
/// (read-only: never written or deleted by KubeClaw). Exercised through forged tokens, because a shared service is reached by a
/// manifest-named credential whose env wiring is not this suite's subject.
fn shared_and_external(s: &'static Ssb, backend: Backend) -> Result<()> {
    let url = acme_url();
    let pf = PortForward::start("broker", 8443)?;

    let (ok, _, err) = admin_run(
        &["secret", "set", "ssb-shared", "--from-stdin"],
        Some("shared-v1"),
    )?;
    ensure!(ok, "secret set failed: {err}");
    let ver1 = s
        .meta_version(None, "ssb-shared")?
        .context("secret_meta row for the shared secret")?;
    admin_ok(&[
        "service",
        "add",
        "ssb-acme-shared",
        "--url",
        &url,
        "--auth",
        "bearer",
        "--secret",
        "ssb-shared",
    ])?;
    let sid = s.service_id(None, "ssb-acme-shared")?;
    let token = forge_token(
        s,
        &s.uid_a,
        vec![operator_descriptor(
            &sid,
            SvcSecret::Managed {
                key: "ssb-shared".into(),
            },
        )],
    )?;
    let (st, body) = forged_get(pf.local_port, &token, &sid, "/headers", &[])?;
    ensure!(
        st == 200 && body.contains("Bearer shared-v1"),
        "shared v1: {st} {}",
        scrub(&body)
    );

    let (ok, _, err) = admin_run(
        &["secret", "set", "ssb-shared", "--from-stdin"],
        Some("shared-v2"),
    )?;
    ensure!(ok, "secret set (rotate) failed: {err}");
    let ver2 = s
        .meta_version(None, "ssb-shared")?
        .context("secret_meta row after rotation")?;
    ensure!(ver2 > ver1, "rotation bumps the version ({ver1} -> {ver2})");
    let (st, body) = forged_get(pf.local_port, &token, &sid, "/headers", &[])?;
    ensure!(
        st == 200 && body.contains("Bearer shared-v2") && !body.contains("shared-v1"),
        "the broker's own write invalidates its cache: {st} {}",
        scrub(&body)
    );

    // External reference: read-only.
    backend.create_external("ext-v1")?;
    admin_ok(&[
        "secret",
        "register",
        "ssb-ext",
        "--ref",
        backend.external_ref(),
    ])?;
    admin_ok(&[
        "service",
        "add",
        "ssb-acme-ext",
        "--url",
        &url,
        "--auth",
        "bearer",
        "--secret",
        "ssb-ext",
    ])?;
    let eid = s.service_id(None, "ssb-acme-ext")?;
    let token = forge_token(
        s,
        &s.uid_a,
        vec![operator_descriptor(
            &eid,
            SvcSecret::External {
                r#ref: backend.external_ref().to_string(),
            },
        )],
    )?;
    let (st, body) = forged_get(pf.local_port, &token, &eid, "/headers", &[])?;
    ensure!(
        st == 200 && body.contains("Bearer ext-v1"),
        "external value: {st} {}",
        scrub(&body)
    );
    let (ok, _, _) = admin_run(
        &["secret", "set", "ssb-ext", "--from-stdin"],
        Some("overwrite"),
    )?;
    ensure!(!ok, "a value must not be written to an external secret");
    ensure!(
        backend.read_external()? == "ext-v1",
        "the external value must be untouched"
    );
    let (ok, _, _) = admin_run(&["secret", "rm", "ssb-ext"], None)?;
    ensure!(
        !ok,
        "removing a secret a service references must be refused (409)"
    );
    admin_ok(&["service", "rm", &eid])?;
    admin_ok(&["secret", "rm", "ssb-ext"])?;
    ensure!(
        backend.read_external()? == "ext-v1",
        "removing an external secret removes the pointer only"
    );

    // P5: an external reference into the managed area is refused at registration (Vault has the managed prefix).
    if backend == Backend::Vault {
        let (ok, _, _) = admin_run(
            &[
                "secret",
                "register",
                "ssb-bad",
                "--ref",
                "vault:secret/kubeclaw/shared/ssb-shared#value",
            ],
            None,
        )?;
        ensure!(
            !ok,
            "an external ref under the managed prefix must be refused"
        );
    }
    Ok(())
}

#[test]
fn core_flow_on_the_kubernetes_backend() -> Result<()> {
    core_flow(Backend::Kubernetes)
}

#[test]
fn core_flow_on_the_vault_backend() -> Result<()> {
    core_flow(Backend::Vault)
}

/// P1 in a group: refused, stored nowhere, no model turn, no trace in the database or logs; mixed case and leading whitespace/newlines
/// are consumed too. Positive control: the same service is keyed from a DM afterwards.
#[test]
fn p1_secret_in_a_group_is_refused_and_never_reaches_the_model() -> Result<()> {
    let (s, _g) = prep("kubernetes")?;
    set_mode(&s.uid_a, "a", Mode::C)?;
    s.add_service(WHO_A, &unique("conv-p1-add"), "grp", &acme_url(), "bearer")?;
    let id = s.service_id(s.a(), "grp")?;
    let canary = unique("sk-group-canary");
    let llm_before = llm_call_count()?;

    for kind in ["group", "unspecified"] {
        for text in [
            format!("/secret grp {canary}"),
            format!("  \n/SeCrEt grp {canary}"),
        ] {
            let reply = s.say_kind(WHO_A, &unique("conv-p1"), kind, &text)?;
            ensure!(
                reply.text.contains("Not stored"),
                "{kind}: {}",
                scrub(&reply.text)
            );
            ensure!(
                !reply.text.contains(&canary),
                "{kind}: the reply must not echo the value"
            );
            ensure!(
                s.meta_version(s.a(), &id)?.is_none(),
                "{kind}: nothing may be stored"
            );
        }
    }
    ensure!(
        llm_call_count()? == llm_before,
        "the fake LLM must not have been called for any of these messages"
    );
    assert_absent_from_postgres(&canary)?;
    assert_absent_from_logs(&canary, &["coordinator", "broker"])?;

    s.key_service(WHO_A, &unique("conv-p1-dm"), "grp", ACME, &canary)?;
    ensure!(
        s.meta_version(s.a(), &id)?.is_some(),
        "control: the same value is stored from a DM"
    );
    Ok(())
}

/// An operator template ("each user supplies a key"): not keyed -> "needs your key"; keyed -> works; another user is not keyed;
/// deleting the template deletes every user's key. No `services:*` grant is needed to use a template (mode A user).
#[test]
fn template_needs_your_key_then_works_and_cascades() -> Result<()> {
    let (s, _g) = prep("kubernetes")?;
    set_mode(&s.uid_a, "a", Mode::A)?;
    set_mode(&s.uid_b, "b", Mode::A)?;
    admin_ok(&[
        "service",
        "add",
        "ssb-tmpl",
        "--url",
        &acme_url(),
        "--auth",
        "bearer",
        "--per-user",
    ])?;
    let id = s.service_id(None, "ssb-tmpl")?;
    let conv = unique("conv-tmpl");

    let unkeyed = s.call(WHO_A, &conv, "ssb-tmpl", json!({"path": "/headers"}))?;
    ensure!(
        unkeyed.contains("/secret ssb-tmpl"),
        "an unkeyed template says how to key it: {}",
        scrub(&unkeyed)
    );

    let key = unique("sk-tmpl");
    // templates need no preview: the operator fixed the host
    let stored = s.say(WHO_A, &conv, &format!("/secret ssb-tmpl {key}"))?;
    ensure!(
        stored.text.contains("Stored your key"),
        "template store: {}",
        scrub(&stored.text)
    );
    let text = s.call(WHO_A, &conv, "ssb-tmpl", json!({"path": "/headers"}))?;
    ensure!(
        echoed_header(&echoed(&text)?, "Authorization") == bearer(&key),
        "keyed template: {}",
        scrub(&text)
    );

    let other = s.call(
        WHO_B,
        &unique("conv-tmpl-b"),
        "ssb-tmpl",
        json!({"path": "/headers"}),
    )?;
    ensure!(
        other.contains("/secret ssb-tmpl") && !other.contains(&key),
        "another user's key is not used: {}",
        scrub(&other)
    );

    ensure!(
        s.meta_version(s.a(), &id)?.is_some(),
        "the user's key row exists before the template is deleted"
    );
    admin_ok(&["service", "rm", &id])?;
    ensure!(
        s.meta_version(s.a(), &id)?.is_none(),
        "deleting the template deletes every user's key"
    );
    Ok(())
}

/// P6: a service whose host resolves to a cluster IP (inside KUBECLAW_INTERNAL_RANGES) or to private space that the policy does not
/// admit is denied by the broker (`destination_denied`), whatever the policy says about the NAME. Control: the admitted fixture works.
#[test]
fn p6_cluster_and_private_addresses_are_denied() -> Result<()> {
    let (s, _g) = prep("kubernetes")?;
    set_mode(&s.uid_a, "a", Mode::C)?;
    let conv = unique("conv-p6");
    for (name, host, denied) in [
        ("goodhost", ACME, false),
        ("clusterhost", "cluster.acme.test", true),
        ("privhost", "private.acme.test", true),
    ] {
        s.add_service(
            WHO_A,
            &conv,
            name,
            &format!("https://{host}:{ACME_PORT}"),
            "bearer",
        )?;
        let key = unique("sk-p6");
        s.key_service(WHO_A, &conv, name, host, &key)?;
        let text = s.call(WHO_A, &conv, name, json!({"path": "/headers"}))?;
        if denied {
            ensure!(
                text.contains("destination_denied") && !text.contains(&key),
                "{name} ({host}) must be denied: {}",
                scrub(&text)
            );
        } else {
            ensure!(
                echoed_header(&echoed(&text)?, "Authorization") == bearer(&key),
                "control {name}: {}",
                scrub(&text)
            );
        }
    }
    Ok(())
}

/// P4 / P3 / header stripping at the broker, with tokens the coordinator would never mint: a token for user B cannot stamp A's key;
/// an external secret on a user-owned descriptor, a key that is not the service id, and a descriptor naming another host (the stored
/// binding says api.acme.test) are all refused; client `Authorization`/`X-Api-Key`/`Host` are dropped or replaced.
#[test]
fn p4_p3_forged_descriptors_are_refused_and_client_headers_are_stripped() -> Result<()> {
    let (s, _g) = prep("kubernetes")?;
    set_mode(&s.uid_a, "a", Mode::C)?;
    let conv = unique("conv-p4");
    s.add_service(WHO_A, &conv, "forge", &acme_url(), "bearer")?;
    let id = s.service_id(s.a(), "forge")?;
    let key = unique("sk-forge");
    s.key_service(WHO_A, &conv, "forge", ACME, &key)?;
    let pf = PortForward::start("broker", 8443)?;
    let get =
        |tok: &str, extra: &[(&str, &str)]| forged_get(pf.local_port, tok, &id, "/headers", extra);

    let good = forge_token(s, &s.uid_a, vec![user_descriptor(&s.uid_a, &id, ACME)])?;
    let (st, body) = get(&good, &[])?;
    ensure!(
        st == 200 && body.contains(&format!("Bearer {key}")),
        "control: {st} {}",
        scrub(&body)
    );

    let refused = |label: &str, tok: String| -> Result<()> {
        let (st, body) = get(&tok, &[])?;
        ensure!(
            (400..500).contains(&st) && !body.contains(&key),
            "{label} must be refused and leak nothing: {st} {}",
            scrub(&body)
        );
        Ok(())
    };
    refused(
        "P4: a token acting for user B naming A's service",
        forge_token(s, &s.uid_b, vec![user_descriptor(&s.uid_a, &id, ACME)])?,
    )?;
    let mut external = user_descriptor(&s.uid_a, &id, ACME);
    external.secret = SvcSecret::External {
        r#ref: "k8s:anything#value".to_string(),
    };
    refused(
        "an external secret on a user-owned descriptor",
        forge_token(s, &s.uid_a, vec![external])?,
    )?;
    let mut wrong_key = user_descriptor(&s.uid_a, &id, ACME);
    wrong_key.secret = SvcSecret::Managed {
        key: "00000000-0000-4000-8000-000000000001".to_string(),
    };
    refused(
        "a managed key that is not the service id",
        forge_token(s, &s.uid_a, vec![wrong_key])?,
    )?;

    let moved = forge_token(
        s,
        &s.uid_a,
        vec![user_descriptor(&s.uid_a, &id, "other.acme.test")],
    )?;
    let (st, body) = get(&moved, &[])?;
    ensure!(
        (400..500).contains(&st) && body.contains("binding_mismatch") && !body.contains(&key),
        "P3: the key was stored for {ACME}, not other.acme.test: {st} {body}"
    );

    // Descriptors past their own expiry while the token (a long background Job's) is still valid: the service is refused like
    // an unknown one (403, not the 401 of a dead token) and nothing is stamped.
    let now = chrono::Utc::now().timestamp();
    let stale = forge_token_expiring(
        s,
        &s.uid_a,
        vec![user_descriptor(&s.uid_a, &id, ACME)],
        now + 3600,
        now - 5,
    )?;
    let (st, body) = get(&stale, &[])?;
    ensure!(
        st == 403 && !body.contains(&key),
        "expired descriptors must be refused as an unknown service (403): {st} {}",
        scrub(&body)
    );
    let live = forge_token_expiring(
        s,
        &s.uid_a,
        vec![user_descriptor(&s.uid_a, &id, ACME)],
        now + 3600,
        now + 600,
    )?;
    let (st, body) = get(&live, &[])?;
    ensure!(
        st == 200 && body.contains(&format!("Bearer {key}")),
        "a long token with live descriptors works: {st} {}",
        scrub(&body)
    );

    let (st, _) = forged_get(
        pf.local_port,
        &good,
        "00000000-0000-4000-8000-0000000000aa",
        "/headers",
        &[],
    )?;
    ensure!(
        (400..500).contains(&st),
        "a service id with no descriptor in the token must be refused: {st}"
    );

    let mut header = user_descriptor(&s.uid_a, &id, ACME);
    header.position = ServicePosition::Header {
        name: "X-Api-Key".to_string(),
    };
    let tok = forge_token(s, &s.uid_a, vec![header])?;
    let (st, body) = get(
        &tok,
        &[
            ("Authorization", "Bearer attacker"),
            ("X-Api-Key", "attacker"),
            ("Host", "evil.example"),
        ],
    )?;
    ensure!(st == 200, "header-position stamping: {st} {}", scrub(&body));
    let v: Value = serde_json::from_str(&body).with_context(|| format!("echo body: {body}"))?;
    ensure!(
        echoed_header(&v, "X-Api-Key") == Some(key.clone()),
        "the position header carries the stored key: {}",
        scrub(&body)
    );
    ensure!(
        echoed_header(&v, "Authorization").is_none(),
        "a client Authorization must be dropped: {}",
        scrub(&body)
    );
    ensure!(
        echoed_header(&v, "Host") == Some(format!("{ACME}:{ACME_PORT}"))
            && !body.contains("attacker"),
        "client Host/X-Api-Key replaced: {}",
        scrub(&body)
    );
    Ok(())
}

/// Runs a workload-labelled Job that tries broker:8444 and, as a control, broker:8443; returns the two HTTP status codes.
fn probe_broker_ports() -> Result<(String, String)> {
    let name = "ssb-port-probe";
    let _ = kubectl(&[
        "-n",
        NAMESPACE,
        "delete",
        "job",
        name,
        "--ignore-not-found",
        "--wait=true",
    ]);
    let host = format!("broker.{NAMESPACE}.svc.cluster.local");
    let script = format!(
        "curl -s -o /dev/null -w 'S8444=%{{http_code}}\\n' --max-time 8 -X PUT http://{host}:8444/internal/secrets; \
         curl -s -o /dev/null -w 'S8443=%{{http_code}}\\n' --max-time 8 http://{host}:8443/; true"
    );
    let manifest = format!(
        r#"apiVersion: batch/v1
kind: Job
metadata:
  name: {name}
  namespace: {NAMESPACE}
  labels:
    kubeclaw.io/workload: "true"
spec:
  backoffLimit: 0
  activeDeadlineSeconds: 90
  ttlSecondsAfterFinished: 300
  template:
    metadata:
      labels:
        kubeclaw.io/workload: "true"
    spec:
      restartPolicy: Never
      automountServiceAccountToken: false
      dnsPolicy: "None"
      dnsConfig:
        nameservers: ["10.96.0.53"]
      containers:
        - name: probe
          image: curlimages/curl:8.10.1
          command: ["/bin/sh", "-c", "{script}"]
"#
    );
    kubectl_apply_in(NAMESPACE, &manifest)?;
    wait_until(
        "the port-probe Job to succeed",
        Duration::from_secs(150),
        Duration::from_secs(2),
        || Ok(job_succeeded(name)?.then_some(())),
        || "the Job has not succeeded".to_string(),
    )?;
    let logs = kubectl(&["-n", NAMESPACE, "logs", &format!("job/{name}")])?;
    let field = |prefix: &str| -> Result<String> {
        logs.lines()
            .find_map(|l| l.strip_prefix(prefix))
            .map(|v| v.trim().to_string())
            .with_context(|| format!("the probe printed no {prefix} line: {logs}"))
    };
    Ok((field("S8444=")?, field("S8443=")?))
}

/// P7: a workload pod cannot reach broker:8444 (control: it reaches 8443); `secret-admin` tokens are refused on 8443 and other tokens
/// on 8444; a replayed `secret-admin` token and one with the wrong `op` are refused (control: a fresh, correct one writes).
#[test]
fn p7_workloads_cannot_reach_8444_and_token_types_are_port_bound() -> Result<()> {
    let (s, _g) = prep("kubernetes")?;
    let (s8444, s8443) = probe_broker_ports()?;
    ensure!(
        s8443 != "000",
        "control: a workload must reach broker:8443 (got {s8443})"
    );
    ensure!(
        s8444 == "000",
        "a workload pod must not reach broker:8444 (got HTTP {s8444})"
    );

    let internal = PortForward::start("broker", 8444)?;
    let public = PortForward::start("broker", 8443)?;
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()?;
    let url = format!("http://127.0.0.1:{}/internal/secrets", internal.local_port);
    let value = "p7-value";
    let body = json!({"owner": null, "key": "ssb-p7", "value": value, "binding": null});
    let op = kubeclaw_broker::token::secret_admin_op_hash("PUT", None, "ssb-p7", None, Some(value));

    // a capability token on the internal port
    let cap = s.ring.mint(
        "ssb-p7",
        &s.uid_a,
        &[CredentialId("echo-credentialed".to_string())],
        Duration::from_secs(60),
    )?;
    let r = client
        .put(&url)
        .header(INTERNAL_HEADER, &cap)
        .json(&body)
        .send()?;
    ensure!(
        r.status().as_u16() == 401,
        "8444 must refuse a capability token with 401 (got {})",
        r.status()
    );
    // the wrong op
    let wrong = s.ring.mint_secret_admin(&"ab".repeat(32))?;
    let r = client
        .put(&url)
        .header(INTERNAL_HEADER, &wrong)
        .json(&body)
        .send()?;
    ensure!(r.status().as_u16() == 403, "a secret-admin token whose op does not match the request must be refused with 403 (got {})", r.status());
    // control: a fresh, correct secret-admin token writes
    let good = s.ring.mint_secret_admin(&op)?;
    let r = client
        .put(&url)
        .header(INTERNAL_HEADER, &good)
        .json(&body)
        .send()?;
    ensure!(
        r.status().is_success(),
        "control: a correct secret-admin token must write (got {})",
        r.status()
    );
    // replay of the same token
    let r = client
        .put(&url)
        .header(INTERNAL_HEADER, &good)
        .json(&body)
        .send()?;
    ensure!(
        r.status().as_u16() == 401,
        "a replayed secret-admin token must be refused with 401 (got {})",
        r.status()
    );
    // cleanup of the secret the control wrote
    let del_op = kubeclaw_broker::token::secret_admin_op_hash("DELETE", None, "ssb-p7", None, None);
    let del = s.ring.mint_secret_admin(&del_op)?;
    let r = client
        .delete(&url)
        .header(INTERNAL_HEADER, &del)
        .json(&json!({"owner": null, "key": "ssb-p7", "value": null, "binding": null}))
        .send()?;
    ensure!(
        r.status().is_success(),
        "cleanup delete failed ({})",
        r.status()
    );

    // A secret-admin token on the public port. `echo-credentialed` is a route that REQUIRES a valid capability token (a
    // credentialless passthrough entry would answer 200 to anything, which would make this check vacuous): the controls show it
    // refuses no token and serves a capability token, then the secret-admin token is refused with the same 401.
    let public_url = format!(
        "http://127.0.0.1:{}/echo-credentialed/get",
        public.local_port
    );
    let none = client.get(&public_url).send()?;
    ensure!(
        none.status().as_u16() == 401,
        "control: 8443 must refuse a request with no token (got {})",
        none.status()
    );
    let ok = client
        .get(&public_url)
        .header("x-kubeclaw-token", &cap)
        .send()?;
    ensure!(
        ok.status().is_success(),
        "control: the capability token must work on 8443 (got {})",
        ok.status()
    );
    let admin_tok = s.ring.mint_secret_admin(&op)?;
    let r = client
        .get(&public_url)
        .header("x-kubeclaw-token", &admin_tok)
        .send()?;
    ensure!(
        r.status().as_u16() == 401,
        "8443 must refuse a secret-admin token with 401 (got {})",
        r.status()
    );
    Ok(())
}

/// P8: a scheduled turn is not DIRECT, so it mints no per-user credential. Control: the same call made interactively works.
#[test]
fn p8_scheduled_turns_get_no_per_user_credential() -> Result<()> {
    let (s, _g) = prep("kubernetes")?;
    set_mode(&s.uid_a, "a", Mode::C)?;
    let conv = unique("conv-p8");
    s.add_service(WHO_A, &conv, "sched", &acme_url(), "bearer")?;
    let key = unique("sk-sched");
    s.key_service(WHO_A, &conv, "sched", ACME, &key)?;
    let live = s.call(WHO_A, &conv, "sched", json!({"path": "/headers"}))?;
    ensure!(
        echoed_header(&echoed(&live)?, "Authorization") == bearer(&key),
        "control (interactive): {}",
        scrub(&live)
    );

    let payload = format!(
        "CALL_TOOL:{TOOL}:{}",
        json!({"service": "sched", "path": "/headers"})
    );
    let at = (chrono::Utc::now() + chrono::Duration::seconds(40)).to_rfc3339();
    let created = s.say(
        WHO_A,
        &conv,
        &format!(
            "CALL_TOOL:kubeclaw/schedule_turn:{}",
            json!({"payload": payload, "at": at})
        ),
    )?;
    let schedule_id = first_json_object(&created.text)?["schedule_id"]
        .as_str()
        .map(str::to_string)
        .with_context(|| format!("no schedule_id in: {}", scrub(&created.text)))?;
    let after = s.dev.vehicle.last_seq()?;
    let fired = s
        .dev
        .vehicle
        .wait_reply(&conv, after, Duration::from_secs(180));
    let _ = psql_scalar(&format!("DELETE FROM schedule WHERE id = '{schedule_id}'"));
    let fired = fired?;
    ensure!(
        fired.text.contains("direct conversation"),
        "a scheduled turn must be refused a per-user credential: {}",
        scrub(&fired.text)
    );
    ensure!(
        !fired.text.contains(&key),
        "the key must not appear: {}",
        scrub(&fired.text)
    );
    Ok(())
}

/// A disabled user is refused (the turn and `/secret`); re-enabling restores service. Control before and after.
#[test]
fn disabled_user_is_refused() -> Result<()> {
    struct Reenable;
    impl Drop for Reenable {
        fn drop(&mut self) {
            let _ = admin_run(&["user", "enable", USER_B], None);
        }
    }
    let (s, _g) = prep("kubernetes")?;
    set_mode(&s.uid_b, "b", Mode::C)?;
    let conv = unique("conv-dis");
    s.add_service(WHO_B, &conv, "bsvc", &acme_url(), "bearer")?;
    let id = s.service_id(s.b(), "bsvc")?;
    let key = unique("sk-dis");
    s.key_service(WHO_B, &conv, "bsvc", ACME, &key)?;
    let live = s.call(WHO_B, &conv, "bsvc", json!({"path": "/headers"}))?;
    ensure!(
        echoed_header(&echoed(&live)?, "Authorization") == bearer(&key),
        "control before disable: {}",
        scrub(&live)
    );
    let version = s.meta_version(s.b(), &id)?;

    let _re = Reenable;
    admin_ok(&["user", "disable", USER_B])?;
    let denied = s.say(
        WHO_B,
        &conv,
        &format!(
            "CALL_TOOL:{TOOL}:{}",
            json!({"service": "bsvc", "path": "/headers"})
        ),
    )?;
    let blob = format!(
        "{} {:?} {:?}",
        denied.text, denied.error_code, denied.error_message
    );
    ensure!(
        blob.contains("not permitted") && blob.contains("no access") && !blob.contains(&key),
        "a disabled user's turn is refused: {}",
        scrub(&blob)
    );
    let paste = s.say(
        WHO_B,
        &conv,
        &format!("/secret bsvc {}", unique("sk-dis-2")),
    )?;
    ensure!(
        !paste.text.contains("Stored your key"),
        "a disabled user cannot store a key: {}",
        scrub(&paste.text)
    );
    ensure!(
        s.meta_version(s.b(), &id)? == version,
        "the stored key must be unchanged"
    );

    admin_ok(&["user", "enable", USER_B])?;
    let again = s.call(WHO_B, &conv, "bsvc", json!({"path": "/headers"}))?;
    ensure!(
        echoed_header(&echoed(&again)?, "Authorization") == bearer(&key),
        "control after enable: {again}"
    );
    Ok(())
}

/// P10: with the boundary policy absent, modes B and C create nothing even with the grants, and an existing user service stops
/// working (the broker refuses user-owned descriptors). Restoring the policy restores both.
#[test]
fn p10_policy_absent_refuses_modes_b_and_c_even_with_grants() -> Result<()> {
    let (s, _g) = prep("kubernetes")?;
    let conv = unique("conv-p10");
    set_mode(&s.uid_a, "a", Mode::C)?;
    s.add_service(WHO_A, &conv, "p10ctl", &acme_url(), "bearer")?;
    let key = unique("sk-p10");
    s.key_service(WHO_A, &conv, "p10ctl", ACME, &key)?;
    let live = s.call(WHO_A, &conv, "p10ctl", json!({"path": "/headers"}))?;
    ensure!(
        echoed_header(&echoed(&live)?, "Authorization") == bearer(&key),
        "control (policy present): {}",
        scrub(&live)
    );
    ensure!(
        s.service_count(&s.uid_a)? == 1,
        "one service before the policy goes away"
    );

    ensure_policy(s, false)?;
    for mode in [Mode::B, Mode::C] {
        set_mode(&s.uid_a, "a", mode)?;
        s.add_service(WHO_A, &conv, "p10new", &acme_url(), "bearer")?;
        ensure!(
            s.service_count(&s.uid_a)? == 1,
            "with no policy, neither B nor C may create a service"
        );
    }
    let dead = s.call(WHO_A, &conv, "p10ctl", json!({"path": "/headers"}))?;
    ensure!(
        dead.contains("p10ctl is not available") && !dead.contains(&key) && !dead.contains("Bearer"),
        "with no policy a user service must be refused as not available (the specific pre-dispatch refusal): {}",
        scrub(&dead)
    );

    ensure_policy(s, true)?;
    let back = s.call(WHO_A, &conv, "p10ctl", json!({"path": "/headers"}))?;
    ensure!(
        echoed_header(&echoed(&back)?, "Authorization") == bearer(&key),
        "control (policy restored): {}",
        scrub(&back)
    );
    s.add_service(WHO_A, &conv, "p10new", &acme_url(), "bearer")?;
    ensure!(
        s.service_count(&s.uid_a)? == 2,
        "creation works again once the policy is back"
    );
    Ok(())
}

/// The `file` backend is read-only for managed secrets (it is the cluster default, so `RestoreCluster` leaves the broker on it):
/// - admin `secret set` (the CLI prints the `backend_read_only` condition as "read-only") and a user paste are refused and store
///   nothing;
/// - every way to create a service that needs a managed key (the `service_add` tool, `service add --per-user`, `service add
///   --secret`) is refused up front with "this deployment cannot store keys", while the same adds succeed on `kubernetes`;
/// - a service created on `kubernetes` and then orphaned by a switch to `file` can still be removed: `service_remove` completes
///   and the row is gone (the live F1 regression check: the file backend answers every delete with `backend_read_only`).
#[test]
fn file_backend_answers_backend_read_only() -> Result<()> {
    const REFUSED: &str = "this deployment cannot store keys";
    let (s, _g) = prep("kubernetes")?;
    set_mode(&s.uid_a, "a", Mode::C)?;
    let conv = unique("conv-file");

    // Positive control on kubernetes: the tool, a template and a shared-secret service are all created.
    s.add_service(WHO_A, &conv, "romode", &acme_url(), "bearer")?;
    let id = s.service_id(s.a(), "romode")?;
    let tpl = unique("ssb-tpl");
    let shared_secret = unique("ssb-sec");
    let (ok, out, err) = admin_run(
        &[
            "service",
            "add",
            &tpl,
            "--url",
            "https://tpl.acme.test",
            "--auth",
            "bearer",
            "--per-user",
        ],
        None,
    )?;
    ensure!(
        ok,
        "control: a per-user template on kubernetes: {out} {err}"
    );
    let (ok, out, err) = admin_run(
        &["secret", "set", &shared_secret, "--from-stdin"],
        Some("value"),
    )?;
    ensure!(ok, "control: secret set on kubernetes: {out} {err}");
    let shared_svc = unique("ssb-shr");
    let (ok, out, err) = admin_run(
        &[
            "service",
            "add",
            &shared_svc,
            "--url",
            "https://shr.acme.test",
            "--auth",
            "bearer",
            "--secret",
            &shared_secret,
        ],
        None,
    )?;
    ensure!(
        ok,
        "control: a shared-secret service on kubernetes: {out} {err}"
    );
    // Clean the operator controls so the file-backend refusals below start from a known state.
    for name in [&tpl, &shared_svc] {
        let sid = s.service_id(None, name)?;
        admin_ok(&["service", "rm", &sid])?;
    }
    admin_ok(&["secret", "rm", &shared_secret])?;

    ensure_backend("file")?;

    let (ok, out, err) = admin_run(&["secret", "set", "ssb-ro", "--from-stdin"], Some("value"))?;
    ensure!(
        !ok && format!("{out}{err}").contains("read-only"),
        "admin set on the file backend: ok={ok} {out} {err}"
    );
    ensure!(
        s.meta_version(None, "ssb-ro")?.is_none(),
        "nothing may be recorded"
    );

    // Every creation that needs a managed key is refused up front, and creates nothing.
    let before = s.service_count(&s.uid_a)?;
    let refused = s.add_service(WHO_A, &conv, "rofresh", &acme_url(), "bearer")?;
    ensure!(
        refused.contains(REFUSED),
        "the service_add tool on file: {}",
        scrub(&refused)
    );
    ensure!(
        s.service_count(&s.uid_a)? == before,
        "the refused tool add must create nothing"
    );
    let (ok, out, err) = admin_run(
        &[
            "service",
            "add",
            "rotpl",
            "--url",
            "https://tpl.acme.test",
            "--auth",
            "bearer",
            "--per-user",
        ],
        None,
    )?;
    ensure!(
        !ok && format!("{out}{err}").contains(REFUSED),
        "service add --per-user on file: ok={ok} {out} {err}"
    );
    let (ok, out, err) = admin_run(
        &[
            "service",
            "add",
            "roshr",
            "--url",
            "https://shr.acme.test",
            "--auth",
            "bearer",
            "--secret",
            "ssb-ro",
        ],
        None,
    )?;
    ensure!(
        !ok && format!("{out}{err}").contains(REFUSED),
        "service add --secret on file: ok={ok} {out} {err}"
    );
    ensure!(
        psql_scalar("SELECT count(*) FROM service WHERE name IN ('rotpl','roshr','rofresh')")?
            == "0",
        "no refused add may leave a row"
    );

    // A paste for the existing (kubernetes-era) service is refused as unstorable.
    let key = unique("sk-ro");
    s.say(WHO_A, &conv, "/secret romode")?;
    let r = s.say(WHO_A, &conv, &format!("/secret romode {key}"))?;
    ensure!(
        r.text
            .contains("Not stored. This deployment cannot store keys.")
            && !r.text.contains(&key),
        "a paste on the file backend must be refused as unstorable: {}",
        scrub(&r.text)
    );
    ensure!(s.meta_version(s.a(), &id)?.is_none(), "no secret_meta row");

    // F1: removal must complete on the read-only backend (nothing stored there), not stick in `deleting`.
    let rm = s.say(
        WHO_A,
        &conv,
        &format!(
            "CALL_TOOL:kubeclaw/service_remove:{}",
            json!({"name": "romode"})
        ),
    )?;
    ensure!(
        rm.text.contains("\"removed\":true") || rm.text.contains("removed"),
        "service_remove on file: {}",
        scrub(&rm.text)
    );
    ensure!(
        psql_scalar(&format!("SELECT count(*) FROM service WHERE id = '{id}'"))? == "0",
        "the service row must be gone, not stuck in `deleting`: {}",
        psql_scalar(&format!("SELECT status FROM service WHERE id = '{id}'"))?
    );
    assert_absent_from_postgres(&key)?;
    Ok(())
}

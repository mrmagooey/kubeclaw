// e2e/tests/support/device.rs
//
// Shared fixture for the G7 device-bound identity tests (docs/specs/2026-10-09-v2-device-bound-identity.md): ONE attested channel
// instance `device-e2e` of type `device` (verification adapter_attested), fronted by the reference vehicle (in-cluster
// Deployment `channel-device`, e2e/manifests/channel-device.yaml), a seeded native identity `e2e-user` (user `e2e-device-user`)
// and the echo capability. Brought up once per test binary.
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use serde::Deserialize;

use super::*;

pub const DEVICE_INSTANCE: &str = "device-e2e";
pub const DEVICE_TYPE: &str = "device";
pub const DEVICE_USER: &str = "e2e-device-user";
const ECHO_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";

#[derive(Debug, Clone, Deserialize)]
pub struct Reply {
    pub seq: u64,
    pub turn_id: String,
    pub conversation_ref: String,
    pub text: String,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
}

pub struct Vehicle {
    _pf: PortForward,
    base: String,
    client: reqwest::blocking::Client,
}

impl Vehicle {
    pub fn connect() -> Result<Vehicle> {
        let pf = PortForward::start("channel-device", 8080)?;
        let base = format!("http://127.0.0.1:{}", pf.local_port);
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()?;
        Ok(Vehicle {
            _pf: pf,
            base,
            client,
        })
    }

    /// Returns `(http status, body)`. `body` keys: native_identity, conversation_ref, text, message_id, fingerprint, kind, control, redeliver.
    pub fn post_inbound(&self, body: &serde_json::Value) -> Result<(u16, serde_json::Value)> {
        let r = self
            .client
            .post(format!("{}/inbound", self.base))
            .json(body)
            .send()
            .context("POST /inbound")?;
        let status = r.status().as_u16();
        Ok((status, r.json().unwrap_or(serde_json::Value::Null)))
    }

    pub fn post_identity_event(&self, native: &str, kind: &str, fingerprint: &str) -> Result<u16> {
        let r = self
            .client
            .post(format!("{}/identity-event", self.base))
            .json(&serde_json::json!({"native_identity": native, "kind": kind, "fingerprint": fingerprint}))
            .send()
            .context("POST /identity-event")?;
        Ok(r.status().as_u16())
    }

    /// `POST /retract`: the vehicle sends a `MessageRetracted` frame with exactly these (possibly malformed) values. Returns the HTTP status.
    pub fn post_retract(&self, conversation_ref: &str, native_message_id: &str) -> Result<u16> {
        let r = self
            .client
            .post(format!("{}/retract", self.base))
            .json(&serde_json::json!({"conversation_ref": conversation_ref, "native_message_id": native_message_id}))
            .send()
            .context("POST /retract")?;
        Ok(r.status().as_u16())
    }

    pub fn replies(&self, after: u64) -> Result<(Vec<Reply>, u64)> {
        let v: serde_json::Value = self
            .client
            .get(format!("{}/replies?after={after}", self.base))
            .send()
            .context("GET /replies")?
            .json()?;
        let replies = serde_json::from_value(v["replies"].clone()).context("parsing /replies")?;
        Ok((replies, v["last_seq"].as_u64().unwrap_or(0)))
    }

    pub fn last_seq(&self) -> Result<u64> {
        Ok(self.replies(u64::MAX)?.1)
    }

    /// The first reply for `conv` with `seq > after`, within `budget`.
    pub fn wait_reply(&self, conv: &str, after: u64, budget: Duration) -> Result<Reply> {
        let deadline = Instant::now() + budget;
        loop {
            if let Some(r) = self
                .replies(after)?
                .0
                .into_iter()
                .find(|r| r.conversation_ref == conv)
            {
                return Ok(r);
            }
            if Instant::now() >= deadline {
                bail!("no reply for conversation {conv:?} after seq {after} within {budget:?}");
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    /// Fails if ANY reply for `conv` with `seq > after` shows up within `settle`. Callers pair it with a positive control.
    pub fn assert_no_reply(&self, conv: &str, after: u64, settle: Duration) -> Result<()> {
        let deadline = Instant::now() + settle;
        while Instant::now() < deadline {
            if let Some(r) = self
                .replies(after)?
                .0
                .into_iter()
                .find(|r| r.conversation_ref == conv)
            {
                bail!("unexpected reply for conversation {conv:?}: {r:?}");
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        Ok(())
    }
}

pub struct DeviceEnv {
    pub admin: AdminSession,
    pub vehicle: Vehicle,
}

impl DeviceEnv {
    /// Sends one message as `who` and waits for its reply on `conv`.
    pub fn say_full(
        &self,
        who: &str,
        conv: &str,
        kind: &str,
        text: &str,
        fingerprint: &str,
        message_id: &str,
    ) -> Result<Reply> {
        let after = self.vehicle.last_seq()?;
        let (status, body) = self.vehicle.post_inbound(&serde_json::json!({
            "native_identity": who, "conversation_ref": conv, "text": text, "kind": kind,
            "fingerprint": fingerprint, "message_id": message_id,
        }))?;
        ensure!(
            status == 202,
            "the vehicle refused the inbound ({status}): {body}"
        );
        self.vehicle
            .wait_reply(conv, after, Duration::from_secs(90))
    }

    /// A DIRECT message with no fingerprint and a fresh message id.
    pub fn say(&self, who: &str, conv: &str, text: &str) -> Result<Reply> {
        self.say_full(who, conv, "direct", text, "", &unique("m"))
    }
}

/// Fails fast, naming the command, when the cluster predates this change (the overlay and the images are applied only by
/// `kubectl apply -k e2e/manifests` / `bash e2e/build-images.sh`).
pub fn device_configured() -> Result<()> {
    kubectl(&["-n", NAMESPACE, "get", "deployment/channel-device", "-o", "name"]).map_err(|e| {
        anyhow::anyhow!(
            "PRECONDITION: deployment/channel-device is missing ({e:#}): run `bash e2e/build-images.sh` then \
             `kubectl --context kubeclaw-e2e apply -k e2e/manifests` (cluster-up.sh does both)"
        )
    })?;
    // The deployed coordinator must know the scheme: a stale image would answer the seed below with an opaque CHECK violation.
    let has_role = psql_scalar("SELECT count(*) FROM role WHERE name = 'attested-ceiling'")?;
    ensure!(
        has_role.trim() == "1",
        "PRECONDITION: the role attested-ceiling does not exist (migration 0033 not applied): the deployed coordinator image predates \
         G7; run `bash e2e/build-images.sh` then `kubectl --context kubeclaw-e2e apply -k e2e/manifests` and restart deployment/coordinator"
    );
    Ok(())
}

/// Once per test binary: bring up broker+coordinator, seed the attested instance and its native `e2e-user`, hand the vehicle its
/// credential and wait for it.
pub fn device_env() -> &'static DeviceEnv {
    static ENV: OnceLock<DeviceEnv> = OnceLock::new();
    ENV.get_or_init(|| {
        let _ring = shared_ring();
        device_configured().unwrap_or_else(|e| panic!("{e:#}"));
        let admin = admin_session("e2e-device-admin", "device-admin-pw-e2e").expect("admin session");
        let credential = seed_e2e_fixture_with_capability_and_type(
            DEVICE_INSTANCE,
            DEVICE_TYPE,
            DEVICE_USER,
            &["capability:echo"],
            &[("echo", ECHO_ENDPOINT, &[])],
            &[
                "--verification", "adapter_attested",
                "--capability-identity-claims", r#"echo:{"username":true,"groups":{"prefixes":["auth"]}}"#,
            ],
        )
        .expect("seeding the attested device fixture");
        // Anonymous turns need a funded channel-level llm_turn bucket (quota fails closed for the anonymous principal otherwise).
        psql_scalar("DELETE FROM quota_bucket WHERE channel_instance_id = 'device-e2e' AND principal IS NULL").expect("clearing the old bucket");
        psql_scalar("INSERT INTO quota_bucket (principal, channel_instance_id, kind, tokens, capacity, refill_per_second, updated_at) VALUES (NULL, 'device-e2e', 'llm_turn', 1000.0, 1000.0, 10.0, now())").expect("anonymous llm_turn bucket");
        create_binary_secret("channel-device-credentials", "credential", credential.as_bytes()).expect("credential secret");
        restart_deployment_and_wait_stable("channel-device", "app=channel-device").unwrap_or_else(|e| {
            panic!("channel-device never became ready ({e:#}); if the pod shows ErrImageNeverPull run `bash e2e/build-images.sh`")
        });
        wait_for_ready("capability-echo").expect("capability-echo");
        let vehicle = Vehicle::connect().expect("vehicle port-forward");
        // The vehicle registers asynchronously: a first DM proves the link is up (retry while the session attaches).
        let env = DeviceEnv { admin, vehicle };
        let mut attached = false;
        for _ in 0..12 {
            let conv = unique("conv-warm");
            let after = env.vehicle.last_seq().expect("vehicle /replies");
            let _ = env.vehicle.post_inbound(&serde_json::json!({"native_identity": "e2e-user", "conversation_ref": conv, "text": "warm-up", "kind": "direct", "message_id": unique("w")}));
            if env.vehicle.wait_reply(&conv, after, Duration::from_secs(10)).is_ok() {
                attached = true;
                break;
            }
        }
        assert!(attached, "the vehicle never attached to the coordinator (pod logs: kubectl -n kubeclaw-e2e logs deploy/channel-device)");
        env
    })
}

/// Read-modify-write on a GLOBAL ceiling role through the real admin CLI (`role put` REPLACES the set). `add`/`remove` are
/// resource strings (`tool:x`). Serial e2e only (the GET-then-PUT is not atomic across callers).
pub fn set_ceiling_role(env: &DeviceEnv, role: &str, add: &[&str], remove: &[&str]) -> Result<()> {
    let current = env.admin.json(&["role", "get", role])?;
    let mut perms: Vec<serde_json::Value> = current["permissions"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    perms.retain(|p| !(p["verb"] == "invoke" && remove.iter().any(|r| p["resource"] == *r)));
    for r in add {
        if !perms
            .iter()
            .any(|p| p["verb"] == "invoke" && p["resource"] == *r)
        {
            perms.push(serde_json::json!({"verb": "invoke", "resource": r}));
        }
    }
    let path = std::env::temp_dir().join(format!(
        "kubeclaw-e2e-device-{role}-{}.json",
        std::process::id()
    ));
    std::fs::write(&path, serde_json::json!({"permissions": perms}).to_string())?;
    let (ok, _out, err) = run_admin_cli(
        &env.admin.binary,
        &env.admin.addr,
        &[
            "role",
            "put",
            role,
            "--file",
            path.to_str().unwrap(),
            "--token",
            &env.admin.token,
        ],
        None,
    )?;
    let _ = std::fs::remove_file(&path);
    ensure!(ok, "role put {role} failed: {err}");
    Ok(())
}

/// Registers a pid-unique probe tool and grants it to `DEVICE_USER` AND the device instance's ceiling (both halves of the
/// intersection `authorize()` requires). It is NOT added to any ceiling role. Dropping the guard removes everything (best effort).
pub struct ProbeTool {
    pub name: String,
    env: &'static DeviceEnv,
    role: String,
}
pub fn grant_probe_tool(env: &'static DeviceEnv, suffix: &str) -> Result<ProbeTool> {
    let name = format!("g7_{suffix}_{}", std::process::id());
    let role = format!("g7-role-{suffix}-{}", std::process::id());
    let image =
        resolve_registry_digest_ref("e2e").context("resolving the registry-addon digest ref")?;
    let dir = std::env::temp_dir();
    let write = |n: &str, v: serde_json::Value| -> Result<std::path::PathBuf> {
        let p = dir.join(format!("kubeclaw-e2e-g7-{n}-{}.json", std::process::id()));
        std::fs::write(&p, v.to_string())?;
        Ok(p)
    };
    let tool_file = write(
        &name,
        serde_json::json!({"name": name, "image": image, "description": "g7 probe",
        "args_json_schema": {"type": "object"}, "credentials": ["echo-passthrough"], "resources": {}, "timeout_seconds": 30, "needs_workspace": false}),
    )?;
    let role_file = write(
        &role,
        serde_json::json!({"permissions": [
        {"verb": "invoke", "resource": format!("tool:{name}")}, {"verb": "invoke", "resource": "credential:echo-passthrough"}]}),
    )?;
    let run = |args: &[&str]| -> Result<()> {
        let mut full = args.to_vec();
        full.extend(["--token", &env.admin.token]);
        let (ok, _o, e) = run_admin_cli(&env.admin.binary, &env.admin.addr, &full, None)?;
        ensure!(ok, "kubeclaw-admin {args:?} failed: {e}");
        Ok(())
    };
    run(&[
        "registry",
        "put",
        "tool",
        "--file",
        tool_file.to_str().unwrap(),
    ])?;
    run(&["role", "put", &role, "--file", role_file.to_str().unwrap()])?;
    run(&[
        "binding",
        "create",
        "--role",
        &role,
        "--subject-kind",
        "user",
        "--subject",
        DEVICE_USER,
    ])?;
    run(&[
        "binding",
        "create",
        "--role",
        &role,
        "--subject-kind",
        "channel_instance",
        "--subject",
        DEVICE_INSTANCE,
    ])?;
    let _ = (
        std::fs::remove_file(tool_file),
        std::fs::remove_file(role_file),
    );
    Ok(ProbeTool { name, env, role })
}
impl Drop for ProbeTool {
    fn drop(&mut self) {
        let run = |args: &[&str]| {
            let mut full = args.to_vec();
            full.extend(["--token", &self.env.admin.token]);
            let _ = run_admin_cli(&self.env.admin.binary, &self.env.admin.addr, &full, None);
        };
        let _ = set_ceiling_role(
            self.env,
            "attested-ceiling",
            &[],
            &[&format!("tool:{}", self.name)],
        );
        let _ = set_ceiling_role(
            self.env,
            "unverified-ceiling",
            &[],
            &[&format!("tool:{}", self.name)],
        );
        run(&[
            "binding",
            "delete",
            "--role",
            &self.role,
            "--subject-kind",
            "user",
            "--subject",
            DEVICE_USER,
        ]);
        run(&[
            "binding",
            "delete",
            "--role",
            &self.role,
            "--subject-kind",
            "channel_instance",
            "--subject",
            DEVICE_INSTANCE,
        ]);
        run(&["role", "delete", &self.role]);
        run(&["registry", "delete", "tool", "--name", &self.name]);
    }
}

impl DeviceEnv {
    /// `kubeclaw-admin <args> --token ..`, stdout on success.
    pub fn admin_cli(&self, args: &[&str]) -> Result<String> {
        let mut full = args.to_vec();
        full.extend(["--token", &self.admin.token]);
        let (ok, out, err) = run_admin_cli(&self.admin.binary, &self.admin.addr, &full, None)?;
        ensure!(ok, "kubeclaw-admin {args:?} failed: {err}");
        Ok(out)
    }
    /// Links `aci` to `DEVICE_USER` on the device instance, optionally pinning a fingerprint (operator path).
    pub fn link_aci(&self, aci: &str, fingerprint: Option<&str>) -> Result<()> {
        let provider = format!("channel:{DEVICE_INSTANCE}");
        let mut args = vec!["link-identity", "--provider", &provider, "--subject", aci, "--username", DEVICE_USER];
        if let Some(fp) = fingerprint { args.extend(["--fingerprint", fp]); }
        self.admin_cli(&args).map(|_| ())
    }
    pub fn unlink_aci(&self, aci: &str) {
        let provider = format!("channel:{DEVICE_INSTANCE}");
        let _ = self.admin_cli(&["unlink-identity", "--provider", &provider, "--subject", aci]);
    }
}
pub fn fresh_aci() -> String { uuid_like(&unique("aci")) }
fn uuid_like(seed: &str) -> String { format!("0b1c2d3e-{:04x}-4000-8000-{:012x}", std::process::id() & 0xffff, seed.bytes().fold(0u64, |a, b| a.wrapping_mul(131).wrapping_add(b as u64)) & 0xffff_ffff_ffff) }

/// Deletes this run's link codes on creation and on drop: `MAX_ISSUED_PER_HOUR` counts RETAINED rows and the OIDC principal and its rows
/// survive between runs, so a second run within the hour would otherwise get RateLimited (or hit the live-code cap).
pub struct LinkCodeCleanup;
impl LinkCodeCleanup {
    pub fn new() -> Result<Self> {
        psql_scalar("DELETE FROM link_code")?;
        Ok(LinkCodeCleanup)
    }
}
impl Drop for LinkCodeCleanup {
    fn drop(&mut self) {
        let _ = psql_scalar("DELETE FROM link_code");
    }
}

/// A logged-in OIDC web session whose JIT-provisioned principal holds `grants` (on the user AND the web channel's ceiling).
pub fn oidc_web_requester(grants: &[&str]) -> Result<(OidcWebSession, String, LinkCodeCleanup)> {
    let cleanup = LinkCodeCleanup::new()?;
    let web_cred = seed_e2e_fixture_with_capability_and_type("web-e2e", "web", "web-native-unused", &[], &[], &[])?;
    psql_scalar("INSERT INTO channel_manifest (type, image, credential_mode, verification, features, allowed_entries) VALUES ('web', 'registry.example/kubeclaw-channel-web@sha256:1111111111111111111111111111111111111111111111111111111111111111', 'brokered', 'oidc_jwt', '{}'::jsonb, ARRAY['oidc-token']) ON CONFLICT (type) DO UPDATE SET verification = 'oidc_jwt', allowed_entries = ARRAY['oidc-token']")?;
    let session = start_oidc_web_session(&web_cred, &unique("conv-lc-web"))?;
    session.say("hello", &unique("lc-jit"))?; // JIT-provisions the OIDC principal
    let (principal_id, _username) = find_oidc_provisioned_user()?;
    grant_resources_to_oidc_principal(&principal_id, grants)?;
    Ok((session, principal_id, cleanup))
}

// ---------- `kubeclaw/link_device` through the owner's approval ----------
//
// The tool is offered only in an inbound turn the adapter declared direct and is called only from a strongly verified channel, and every
// call parks on an approval of its owner, who decides it interactively: with `/approve <code>` on the channel, or with their login
// session (the approval UI's credential) on `POST /v1/approvals/:id/decision`. The reference web adapter is both strong (OIDC) and direct,
// but it does not render approval prompts, so the owner decides with the login session. A link code is therefore requested from an OIDC
// web session ([`link_owner`]) and redeemed on the device vehicle, which links the device identity to the web session's principal. The
// device vehicle is attested (weak) and cannot request one.

pub const LINK_TOOL: &str = "kubeclaw/link_device";
const LINK_BUDGET: Duration = Duration::from_secs(90);

/// Grants `DEVICE_USER` `invoke` on `resources` (a role bound to the user and to the device instance) and widens `attested-ceiling` by the
/// same; both undone on drop.
pub struct LinkGrants {
    role: String,
    resources: Vec<String>,
}

impl LinkGrants {
    /// The grants a link code request needs: the tool and the `identity:link` permission.
    pub fn for_link_device(env: &DeviceEnv) -> Result<LinkGrants> {
        LinkGrants::new(env, &[&format!("tool:{LINK_TOOL}"), "identity:link"])
    }

    pub fn new(env: &DeviceEnv, resources: &[&str]) -> Result<LinkGrants> {
        set_ceiling_role(env, "attested-ceiling", resources, &[])?;
        let role = format!("e2e-link-grant-{}", std::process::id());
        let user_id = psql_scalar(&format!(r#"SELECT id FROM "user" WHERE username = '{DEVICE_USER}'"#))?;
        ensure!(!user_id.is_empty(), "HARNESS_BROKEN: no user {DEVICE_USER}");
        psql_scalar(&format!("DELETE FROM role WHERE name = '{role}'"))?;
        for resource in resources {
            psql_scalar(&format!(
                "WITH r AS (INSERT INTO role (name) VALUES ('{role}') ON CONFLICT (name) DO UPDATE SET name = EXCLUDED.name RETURNING id), \
                 rp AS (INSERT INTO role_permission (role_id, verb, resource) SELECT id, 'invoke', '{resource}' FROM r RETURNING role_id) \
                 INSERT INTO role_binding (role_id, subject_kind, subject_id) SELECT id, 'user', '{user_id}' FROM r ON CONFLICT DO NOTHING"
            ))?;
        }
        // The channel's own ceiling is the roles bound to the instance; the cap role above only narrows it, so the grant needs this half too.
        psql_scalar(&format!(
            "INSERT INTO role_binding (role_id, subject_kind, subject_id) SELECT id, 'channel_instance', '{DEVICE_INSTANCE}' FROM role \
             WHERE name = '{role}' ON CONFLICT DO NOTHING"
        ))?;
        Ok(LinkGrants { role, resources: resources.iter().map(|r| r.to_string()).collect() })
    }
}

impl Drop for LinkGrants {
    fn drop(&mut self) {
        let _ = psql_scalar(&format!("DELETE FROM role WHERE name = '{}'", self.role));
        let remove: Vec<&str> = self.resources.iter().map(String::as_str).collect();
        let _ = set_ceiling_role(device_env(), "attested-ceiling", &[], &remove);
        let _ = psql_scalar("DELETE FROM link_code");
    }
}

/// Posts one direct message from the owner without waiting for the reply (a turn that parks on an approval has none yet).
pub fn post_direct(env: &DeviceEnv, conv: &str, text: &str) -> Result<()> {
    let (status, body) = env.vehicle.post_inbound(&serde_json::json!({
        "native_identity": "e2e-user", "conversation_ref": conv, "text": text, "kind": "direct", "fingerprint": "", "message_id": unique("m"),
    }))?;
    ensure!(status == 202, "the vehicle refused the inbound ({status}): {body}");
    Ok(())
}

/// The first reply of `conv` after `after` that satisfies `want`, with the vehicle's last sequence number.
pub fn wait_reply_where(env: &DeviceEnv, conv: &str, after: u64, what: &str, want: impl Fn(&str) -> bool) -> Result<(String, u64)> {
    let seen = std::cell::RefCell::new(Vec::<String>::new());
    wait_until(
        what,
        LINK_BUDGET,
        Duration::from_millis(300),
        || {
            let (replies, last) = env.vehicle.replies(after)?;
            let mine: Vec<String> = replies.into_iter().filter(|r| r.conversation_ref == conv).map(|r| r.text).collect();
            *seen.borrow_mut() = mine.clone();
            Ok(mine.into_iter().find(|t| want(t)).map(|t| (t, last)))
        },
        || format!("{:?}", seen.borrow()),
    )
}

/// The model's call of `kubeclaw/link_device` for `identity` on the device instance (a plain, ASCII-graphic identity).
pub fn link_call(identity: &str) -> String {
    format!("CALL_TOOL:{LINK_TOOL}:{{\"channel_instance\":\"{DEVICE_INSTANCE}\",\"native_identity\":\"{identity}\"}}")
}

/// The owner of a link request: an OIDC web session, its principal, and that principal's interactive login session (a local password
/// set by the operator, then a login), which decides approvals.
pub struct LinkOwner {
    pub session: OidcWebSession,
    pub principal_id: String,
    pub login_token: String,
    _codes: LinkCodeCleanup,
}

const LINK_OWNER_PW: &str = "link-owner-password-1";

/// An OIDC web session whose principal holds `grants` (see [`oidc_web_requester`]) and has an interactive login session.
pub fn link_owner(env: &DeviceEnv, grants: &[&str]) -> Result<LinkOwner> {
    let (session, principal_id, codes) = oidc_web_requester(grants)?;
    let username = psql_scalar(&format!(r#"SELECT username FROM "user" WHERE id = '{principal_id}'"#))?;
    let (ok, _, err) = run_admin_cli(
        &env.admin.binary,
        &env.admin.addr,
        &["user", "set-password", "--username", username.trim(), "--token", &env.admin.token],
        Some(&format!("{LINK_OWNER_PW}\n")),
    )?;
    ensure!(ok, "user set-password for the OIDC principal: {err}");
    let login_token = admin_login_waiting_out_throttle(&env.admin.binary, &env.admin.addr, username.trim(), LINK_OWNER_PW)?;
    Ok(LinkOwner { session, principal_id, login_token, _codes: codes })
}

/// Posts `text` into the web session's conversation on a background thread; the thread returns the turn's final reply. A turn that
/// parks on an approval has no reply until the owner decides it.
pub fn web_say_in_background(session: &OidcWebSession, text: &str) -> std::thread::JoinHandle<Result<String>> {
    let (client, base, token, conv) = (session.client.clone(), session.web_base.clone(), session.id_token.clone(), session.conversation.clone());
    let (text, key) = (text.to_string(), unique("lc-bg"));
    std::thread::spawn(move || final_text(post_message(&client, &base, &token, &conv, &text, &key)?))
}

/// The newest pending `link_device` approval of the owner's web conversation: its id and argument digest (waits for the call to park).
pub fn pending_web_link_approval(owner: &LinkOwner) -> Result<(String, String)> {
    let conv = &owner.session.conversation;
    let row = wait_until(
        "the pending link_device approval of the web conversation",
        LINK_BUDGET,
        Duration::from_millis(300),
        || {
            let row = psql_scalar(&format!(
                "SELECT id::text || '|' || arguments_sha256 FROM approval_request WHERE tool = '{LINK_TOOL}' \
                 AND channel_instance = 'web-e2e' AND conversation_ref = '{conv}' AND state = 'pending' ORDER BY created_at DESC LIMIT 1"
            ))?;
            Ok(if row.trim().is_empty() { None } else { Some(row.trim().to_string()) })
        },
        || format!("no pending approval for {conv}"),
    )?;
    let (id, sha) = row.split_once('|').with_context(|| format!("malformed approval row {row:?}"))?;
    Ok((id.to_string(), sha.to_string()))
}

/// Decides approval `id` with the owner's login session (`approve` or `deny`): the HTTP status and body.
pub fn decide_with_session(env: &DeviceEnv, token: &str, id: &str, sha: &str, decision: &str) -> Result<(u16, serde_json::Value)> {
    let resp = reqwest::blocking::Client::new()
        .post(format!("{}/v1/approvals/{id}/decision", env.admin.addr))
        .bearer_auth(token)
        .json(&serde_json::json!({"decision": decision, "arguments_sha256": sha}))
        .timeout(Duration::from_secs(40))
        .send()
        .context("POST /v1/approvals/:id/decision with the owner's session")?;
    let status = resp.status().as_u16();
    Ok((status, resp.json().unwrap_or(serde_json::Value::Null)))
}

/// The code in a `link_device` tool result (compact JSON after "tool result received: ").
pub fn link_code_in(reply: &str) -> Result<String> {
    let issued = first_json_object(reply)?;
    issued["code"].as_str().map(str::to_string).with_context(|| format!("the tool result carried no code: {reply:?}"))
}

/// Asks for a link code for `identity` on the owner's web session, approves the parked call with the owner's login session, and
/// returns the code. The owner holds the grants of [`link_owner`].
pub fn request_link_code(env: &DeviceEnv, owner: &LinkOwner, identity: &str) -> Result<String> {
    let turn = web_say_in_background(&owner.session, &link_call(identity));
    let (id, sha) = pending_web_link_approval(owner)?;
    let (status, body) = decide_with_session(env, &owner.login_token, &id, &sha, "approve")?;
    ensure!(status == 200, "the owner's session could not approve the link_device call: HTTP {status} {body}");
    let reply = turn.join().map_err(|_| anyhow::anyhow!("the link request thread panicked"))??;
    link_code_in(&reply)
}

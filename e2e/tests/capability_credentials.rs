//! G6b end to end (docs/specs/2026-10-08-v2-capability-credentials.md §15.3): the G6a vehicle (own namespace, own
//! ServiceAccount, projected token) exchanges, receives a broker token for the credentials the operator granted, and
//! calls the existing `echo-credentialed` catalog entry THROUGH the real broker, which stamps the upstream secret the pod
//! never holds. `chat` is declared in the manifest and never granted. Needs the images from `cd e2e && ./cluster-up.sh`
//! (checked by `capability_credentials_configured`). No new overlay setting is needed this cycle.
mod support;

use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use support::*;

static SERIAL: Mutex<()> = Mutex::new(());

const EXT_NS: &str = "kubeclaw-e2e-ext";
const CAP: &str = "external";
const SA: &str = "capability-external";
const ENDPOINT: &str = "http://capability-external.kubeclaw-e2e-ext.svc.cluster.local:8080/mcp";
const DIGEST: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
const ADMIN: &str = "cc-admin";
const ADMIN_PW: &str = "cc-admin-password-1";
const ROLE: &str = "cc-svc-creds";
/// Value of `broker-credentials/demo-secret-token`, stamped on `echo-credentialed` (e2e/cluster-up.sh).
const ECHO_REAL_SECRET: &str = "upstream-secret-abc123";

fn external_manifest(credentials: &[&str]) -> Value {
    json!({
        "name": CAP, "image": format!("registry.example/{CAP}@sha256:{DIGEST}"),
        "endpoint": ENDPOINT, "credentials": credentials, "hooks": [],
        "workload": {"namespace": EXT_NS, "service_account": SA}
    })
}

fn tmp_json(name: &str, v: &Value) -> std::path::PathBuf {
    let p = std::env::temp_dir().join(format!(
        "kubeclaw-e2e-cc-{name}-{}.json",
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

struct Env {
    admin: AdminSession,
    cap_pf: PortForward,
    _serial: std::sync::MutexGuard<'static, ()>,
}

fn cli_raw(admin: &AdminSession, args: &[&str]) -> Result<(bool, String, String)> {
    let mut full = args.to_vec();
    full.extend(["--token", &admin.token]);
    run_admin_cli(&admin.binary, &admin.addr, &full, None)
}

fn cli(admin: &AdminSession, args: &[&str]) -> Result<String> {
    let (ok, out, err) = cli_raw(admin, args)?;
    ensure!(ok, "kubeclaw-admin {args:?} failed: {err}");
    Ok(out)
}

/// A JSON-RPC call straight at the vehicle, carrying a broker-signed identity token (the vehicle refuses callers
/// without one): the status and the parsed body.
fn mcp(env: &Env, method: &str, params: Value) -> Result<(u16, Value)> {
    let jwt = shared_ring().mint_identity("cc-p", "cc-c", "cc-r", CAP, Duration::from_secs(120))?;
    let resp = reqwest::blocking::Client::new()
        .post(format!("http://127.0.0.1:{}/mcp", env.cap_pf.local_port))
        .header("authorization", format!("Bearer {jwt}"))
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))
        .timeout(Duration::from_secs(60))
        .send()
        .with_context(|| format!("{method} to the vehicle"))?;
    let status = resp.status().as_u16();
    let text = resp.text().context("vehicle response body")?;
    Ok((
        status,
        serde_json::from_str(&text).unwrap_or(Value::String(text)),
    ))
}

fn tool(env: &Env, name: &str) -> Result<String> {
    let (status, v) = mcp(env, "tools/call", json!({"name": name, "arguments": {}}))?;
    ensure!(status == 200, "tools/call {name} answered {status}: {v}");
    v["result"]["content"][0]["text"]
        .as_str()
        .map(str::to_string)
        .with_context(|| format!("tool {name} returned no text: {v}"))
}

fn tool_names(env: &Env) -> Result<Vec<String>> {
    let (status, v) = mcp(env, "tools/list", json!({}))?;
    ensure!(status == 200, "tools/list answered {status}: {v}");
    Ok(v["result"]["tools"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|t| t["name"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default())
}

fn audit_high_water() -> Result<i64> {
    psql_scalar("SELECT coalesce(max(id), 0) FROM authz_audit")?
        .parse()
        .context("max(authz_audit.id)")
}

/// The reasons of the exchange's allow rows for `svc:external` after `after`, oldest first.
fn exchange_reasons(after: i64) -> Result<Vec<String>> {
    let out = psql_scalar(&format!(
        "SELECT coalesce(string_agg(reason, E'\\n' ORDER BY id), '') FROM authz_audit WHERE id > {after} AND resource = 'service-token:{CAP}' AND verdict = 'allow'"
    ))?;
    Ok(out
        .lines()
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect())
}

fn bound() -> Result<String> {
    psql_scalar(&format!(
        "SELECT count(*) FROM role_binding rb JOIN role r ON r.id = rb.role_id WHERE r.name = '{ROLE}' AND rb.subject_id = (SELECT id::text FROM \"user\" WHERE username = 'svc:{CAP}')"
    ))
}

fn grant(env: &Env) -> Result<()> {
    let _ = cli_raw(
        &env.admin,
        &[
            "binding",
            "create",
            "--role",
            ROLE,
            "--subject-kind",
            "user",
            "--subject",
            &format!("svc:{CAP}"),
        ],
    );
    ensure!(
        bound()? == "1",
        "svc:{CAP} is not bound to {ROLE} after `binding create`"
    );
    Ok(())
}

fn revoke(env: &Env) -> Result<()> {
    cli(
        &env.admin,
        &[
            "binding",
            "delete",
            "--role",
            ROLE,
            "--subject-kind",
            "user",
            "--subject",
            &format!("svc:{CAP}"),
        ],
    )?;
    ensure!(
        bound()? == "0",
        "svc:{CAP} is still bound to {ROLE} after `binding delete`"
    );
    Ok(())
}

/// Fails fast with the instruction when the cluster predates G6b: the overlay and the images are applied only at
/// cluster-up, and an opaque assertion helps nobody.
fn capability_credentials_configured(env: &Env) -> Result<()> {
    let names = tool_names(env)?;
    ensure!(
        names.iter().any(|n| n == "external_api"),
        "PRECONDITION: the capability-external:e2e image predates G6b (tools: {names:?}): `cd e2e && ./cluster-up.sh`"
    );
    // 17 credential ids are refused by the DEPLOYED coordinator's schema, naming the bound (a pre-G6b coordinator
    // refuses them too, but as unknown catalog ids, never mentioning 16). The ids contain no digits on purpose.
    let ids: Vec<String> = (0..17u8)
        .map(|i| format!("probe-{}", (b'a' + i) as char))
        .collect();
    let probe = tmp_json(
        "probe",
        &external_manifest(&ids.iter().map(String::as_str).collect::<Vec<_>>()),
    );
    let (ok, _, err) = cli_raw(
        &env.admin,
        &[
            "registry",
            "put",
            "capability",
            "--file",
            probe.to_str().unwrap(),
        ],
    )?;
    ensure!(
        !ok && err.contains("more than 16") && err.contains("invalid_manifest"),
        "PRECONDITION: the deployed coordinator does not cap credentials at 16 (ok={ok}, stderr: {err}): it predates G6b -- `cd e2e && ./cluster-up.sh`"
    );
    Ok(())
}

fn env() -> Result<Env> {
    let serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let _ring = shared_ring();
    let admin = admin_session(ADMIN, ADMIN_PW)?;
    workload_identity_configured()?;
    ext_ready()?;
    let env = Env {
        cap_pf: PortForward::start_in(EXT_NS, "capability-external", 8080)?,
        admin,
        _serial: serial,
    };
    capability_credentials_configured(&env)?;
    // Register (a put is a full replace), make sure the principal is enabled, define the role and start UNBOUND.
    let file = tmp_json(
        "manifest",
        &external_manifest(&["echo-credentialed", "chat"]),
    );
    cli(
        &env.admin,
        &[
            "registry",
            "put",
            "capability",
            "--file",
            file.to_str().unwrap(),
        ],
    )?;
    let _ = cli_raw(&env.admin, &["user", "enable", &format!("svc:{CAP}")]);
    let role = tmp_json(
        "role",
        &json!({"permissions": [{"verb": "invoke", "resource": "credential:echo-credentialed"}]}),
    );
    cli(
        &env.admin,
        &["role", "put", ROLE, "--file", role.to_str().unwrap()],
    )?;
    let _ = cli_raw(
        &env.admin,
        &[
            "binding",
            "delete",
            "--role",
            ROLE,
            "--subject-kind",
            "user",
            "--subject",
            &format!("svc:{CAP}"),
        ],
    );
    ensure!(bound()? == "0", "the binding could not be cleared");
    ensure!(tool(&env, "reset_cache")? == "reset_cache ok");
    Ok(env)
}

// ---------- 1: granted reaches the external server with the broker-stamped secret; ungranted is refused ----------

#[test]
fn a_granted_credential_reaches_the_external_service_with_the_broker_stamped_secret_and_an_ungranted_one_is_refused(
) -> Result<()> {
    let env = env()?;
    grant(&env)?;
    let high = audit_high_water()?;
    let out = tool(&env, "external_api")?;
    ensure!(
        out.starts_with("external_api status=200"),
        "the broker token reached echo-credentialed: {out}"
    );
    ensure!(
        out.to_lowercase().contains(ECHO_REAL_SECRET),
        "the upstream saw the credential the BROKER stamped (the pod never held it): {out}"
    );
    // The pod never held the secret: positive control first (the broker's Secret DOES hold it, so a miss below is
    // meaningful), then the vehicle's whole pod spec (env, volumes, args) must not contain it.
    let broker_secret = kubectl(&[
        "-n",
        NAMESPACE,
        "get",
        "secret",
        "broker-credentials",
        "-o",
        r#"go-template={{index .data "demo-secret-token" | base64decode}}"#,
    ])?;
    ensure!(
        broker_secret.trim() == ECHO_REAL_SECRET,
        "positive control: the broker's Secret holds the upstream secret"
    );
    let pods = kubectl(&["-n", EXT_NS, "get", "pods", "-o", "json"])?;
    ensure!(
        pods.contains(SA) && !pods.contains(ECHO_REAL_SECRET),
        "the vehicle pod spec names the secret (or the listing is empty)"
    );
    // Declared in the manifest, never granted: absent from `creds`, so the broker refuses it before dialing.
    let denied = tool(&env, "external_api_denied")?;
    ensure!(
        denied.contains("status=403") && denied.contains("credential not authorized"),
        "the ungranted `chat` entry is refused by the broker: {denied}"
    );
    // One exchange row says it all: what was minted and why `chat` is missing.
    let reasons = exchange_reasons(high)?;
    ensure!(
        reasons == ["exchanged;creds=echo-credentialed;withheld=chat:not_granted"],
        "exactly one exchange row (the second call reused the cached token): {reasons:?}"
    );
    let engine = psql_scalar(&format!(
        "SELECT string_agg(resource || ':' || verdict || ':' || coalesce(via, ''), ',' ORDER BY resource) FROM authz_audit WHERE id > {high} AND resource LIKE 'credential:%'"
    ))?;
    ensure!(
        engine == "credential:chat:deny:capability:external,credential:echo-credentialed:allow:capability:external",
        "the engine's per-credential decision rows: {engine}"
    );
    Ok(())
}

// ---------- 2: removing the grant omits it from the next exchange; the issued token lives until its exp ----------

#[test]
fn removing_the_grant_omits_the_credential_from_the_next_exchange_but_an_issued_token_lives_to_its_exp(
) -> Result<()> {
    let env = env()?;
    grant(&env)?;
    ensure!(tool(&env, "hold_broker")? == "hold_broker exchange=200 broker=yes");
    ensure!(tool(&env, "use_held_broker")?.starts_with("use_held_broker status=200"));
    revoke(&env)?;
    let high = audit_high_water()?;
    ensure!(tool(&env, "reset_cache")? == "reset_cache ok");
    let out = tool(&env, "external_api")?;
    ensure!(
        out == "external_api no_broker_token",
        "the NEXT exchange omits the credential: {out}"
    );
    let reasons = exchange_reasons(high)?;
    ensure!(
        reasons == ["exchanged;withheld=chat:not_granted,echo-credentialed:not_granted"],
        "the audit row explains why: {reasons:?}"
    );
    // The residual (risk 221): the broker is stateless, so the token issued before the removal still works until its
    // own exp (at most 15 minutes). The test does NOT wait that out; it pins that the broker accepts it right now.
    let held = tool(&env, "use_held_broker")?;
    ensure!(
        held.starts_with("use_held_broker status=200"),
        "the already-issued broker token is still honoured by the stateless broker: {held}"
    );
    Ok(())
}

// ---------- 3: a disabled service principal gets nothing ----------

#[test]
fn a_disabled_service_principal_cannot_exchange_and_gets_no_broker_token() -> Result<()> {
    let env = env()?;
    grant(&env)?;
    cli(&env.admin, &["user", "disable", &format!("svc:{CAP}")])?;
    let measured = (|| -> Result<()> {
        ensure!(tool(&env, "reset_cache")? == "reset_cache ok");
        let out = tool(&env, "external_api")?;
        ensure!(
            out.starts_with("external_api exchange=403 principal_disabled"),
            "a disabled principal is refused before any credential is computed: {out}"
        );
        Ok(())
    })();
    let restored = cli(&env.admin, &["user", "enable", &format!("svc:{CAP}")]);
    measured?;
    restored.context("re-enabling svc:external")?;
    ensure!(tool(&env, "reset_cache")? == "reset_cache ok");
    let out = tool(&env, "external_api")?;
    ensure!(
        out.starts_with("external_api status=200"),
        "positive control: enabled again: {out}"
    );
    Ok(())
}

// ---------- 4: the cap, on the deployed coordinator ----------

#[test]
fn seventeen_declared_credentials_are_refused_at_put_naming_the_bound() -> Result<()> {
    let env = env()?; // env() already asserts the refusal as its precondition; this names it as a test
    let ids: Vec<String> = (0..17u8)
        .map(|i| format!("probe-{}", (b'a' + i) as char))
        .collect();
    let file = tmp_json(
        "seventeen",
        &external_manifest(&ids.iter().map(String::as_str).collect::<Vec<_>>()),
    );
    let (ok, _, err) = cli_raw(
        &env.admin,
        &[
            "registry",
            "put",
            "capability",
            "--file",
            file.to_str().unwrap(),
        ],
    )?;
    ensure!(
        !ok && err.contains("more than 16") && err.contains("invalid_manifest"),
        "17 credentials: ok={ok} {err}"
    );
    // Positive control: the 2-credential manifest env() registered is still stored.
    let stored = cli(
        &env.admin,
        &["registry", "get", "capability", "--name", CAP],
    )?;
    ensure!(
        stored.contains("echo-credentialed"),
        "the refused put changed nothing: {stored}"
    );
    Ok(())
}

#[test]
fn zz_teardown_deletes_the_capability_namespace() -> Result<()> {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    // Leave nothing a later (G6a) run would inherit: `external` back to no credentials, then the role (its bindings
    // cascade) and the admin this file created. Cleanup always runs; a failed restore is reported after it.
    let restored = (|| -> Result<()> {
        let admin = admin_session(ADMIN, ADMIN_PW)?;
        let file = tmp_json("restore", &external_manifest(&[]));
        cli(
            &admin,
            &[
                "registry",
                "put",
                "capability",
                "--file",
                file.to_str().unwrap(),
            ],
        )?;
        Ok(())
    })();
    let _ = psql_scalar(&format!("DELETE FROM role WHERE name = '{ROLE}'"));
    // Teardown of the admin this test seeded, not a seed.
    let _ = psql_scalar(&format!(r#"DELETE FROM "user" WHERE username = '{ADMIN}'"#));
    let _ = kubectl(&[
        "delete",
        "namespace",
        EXT_NS,
        "--ignore-not-found",
        "--wait=false",
    ]);
    restored
}

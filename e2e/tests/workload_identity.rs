//! G6a end to end (docs/specs/2026-10-07-v2-workload-identity.md §17.3): a capability installed the way a third-party chart
//! would be -- its OWN namespace (`kubeclaw-e2e-ext`), a dedicated ServiceAccount, a projected token -- is dialled by the
//! real coordinator across namespaces, trades its token for a service delegation through the real broker, and uses it
//! against the mock LLM. Needs the images/overlay from `cd e2e && ./cluster-up.sh` (checked by
//! `workload_identity_configured`). Flood and fake-reviewer cases are integration-only (a real-cluster flood would measure
//! the apiserver); the CA bundle is integration-only (no https capability in e2e).
//!
//! The project's NetworkPolicy of the capability namespace (deploy/reference/) is APPLIED BY THIS TEST. Without it, case 11b
//! would not hold -- the suite says so rather than hiding it.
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
const ADMIN: &str = "wi-admin";
const ADMIN_PW: &str = "wi-admin-password-1";
const CHANNEL: &str = "http-e2e-wi";
const USER: &str = "wi-user";
/// A tool-calling turn makes two model calls (the tool_use, then the final text) around the capability's nested one.
const MODEL_CALLS_PER_TURN: usize = 2;
/// The service principal's id, as a SQL scalar sub-select.
const SVC_PRINCIPAL: &str = "(SELECT id FROM \"user\" WHERE username = 'svc:external')";

/// The `llm_call` bucket's tokens for svc:external.
fn llm_bucket_tokens() -> Result<f64> {
    psql_scalar(&format!(
        "SELECT tokens::float8 FROM quota_bucket WHERE kind = 'llm_call' AND principal = {SVC_PRINCIPAL}"
    ))?
    .parse()
    .context("llm_call bucket tokens")
}

fn manifest(name: &str, endpoint: &str, workload: Option<(&str, &str)>) -> Value {
    let mut m = json!({
        "name": name, "image": format!("registry.example/{name}@sha256:{DIGEST}"),
        "endpoint": endpoint, "credentials": [], "hooks": [], "uses": {"llm": true}
    });
    if let Some((namespace, service_account)) = workload {
        m["workload"] = json!({"namespace": namespace, "service_account": service_account});
    }
    m
}

fn external_manifest() -> Value {
    manifest(CAP, ENDPOINT, Some((EXT_NS, SA)))
}

fn tmp_json(name: &str, v: &Value) -> std::path::PathBuf {
    let p = std::env::temp_dir().join(format!(
        "kubeclaw-e2e-wi-{name}-{}.json",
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
    broker_pf: PortForward,
    fake_llm_pf: PortForward,
    cap_pf: PortForward,
    _serial: std::sync::MutexGuard<'static, ()>,
}

fn env() -> Result<Env> {
    let serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let _ring = shared_ring();
    let admin = admin_session(ADMIN, ADMIN_PW)?;
    workload_identity_configured()?;
    ext_ready()?;
    // Seed the user/channel/grants (the fixture also registers `external` without a workload), then REGISTER with
    // `workload` (a put is a full replace) and give svc:external its grant.
    seed_e2e_fixture_with_capability_and(
        CHANNEL,
        USER,
        &["capability:external", "llm:messages"],
        &[(CAP, ENDPOINT, &[])],
        &["--capability-uses", r#"external:{"llm":true}"#],
    )?;
    let _ = cli_raw(&admin, &["user", "enable", &format!("svc:{CAP}")]);
    let file = tmp_json("manifest", &external_manifest());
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
    let role = tmp_json(
        "role",
        &json!({"permissions": [{"verb": "invoke", "resource": "llm:messages"}]}),
    );
    cli(
        &admin,
        &[
            "role",
            "put",
            "wi-svc-llm",
            "--file",
            role.to_str().unwrap(),
        ],
    )?;
    let _ = cli_raw(
        &admin,
        &[
            "binding",
            "create",
            "--role",
            "wi-svc-llm",
            "--subject-kind",
            "user",
            "--subject",
            &format!("svc:{CAP}"),
        ],
    );
    // Refill the service principal's buckets (60/h defaults would turn reruns into 429s).
    psql_scalar(&format!(
        "UPDATE quota_bucket SET tokens = capacity WHERE principal = {SVC_PRINCIPAL}"
    ))?;
    let env = Env {
        broker_pf: PortForward::start("broker", 8443)?,
        fake_llm_pf: PortForward::start("fake-llm", 8080)?,
        cap_pf: PortForward::start_in(EXT_NS, "capability-external", 8080)?,
        admin,
        _serial: serial,
    };
    // Forget any service token the vehicle cached in an earlier test, so every test starts by exchanging.
    ensure!(tool(&env, "reset_cache")? == "reset_cache ok");
    Ok(env)
}

/// Three dot-separated, non-empty base64url segments: the shape of a JWT (a service token), as opposed to any text.
fn is_jwt_shaped(s: &str) -> bool {
    let segments: Vec<&str> = s.trim().split('.').collect();
    segments.len() == 3
        && segments.iter().all(|seg| {
            !seg.is_empty()
                && seg
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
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

/// A POST to the vehicle's /mcp with an optional bearer; the status and the parsed body.
fn mcp_post(env: &Env, bearer: Option<&str>, name: &str) -> Result<(u16, Value)> {
    let mut req = reqwest::blocking::Client::new()
        .post(format!("http://127.0.0.1:{}/mcp", env.cap_pf.local_port))
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": {}}}))
        .timeout(Duration::from_secs(60));
    if let Some(b) = bearer {
        req = req.header("authorization", format!("Bearer {b}"));
    }
    let resp = req.send().with_context(|| format!("tools/call {name}"))?;
    let status = resp.status().as_u16();
    let text = resp.text().context("tools/call response body")?;
    Ok((
        status,
        serde_json::from_str(&text).unwrap_or(Value::String(text)),
    ))
}

/// An identity token the broker's real key signs for this capability (what the coordinator sends), aud = `aud`.
fn identity_jwt(aud: &str) -> Result<String> {
    shared_ring().mint_identity("wi-p", "wi-c", "wi-r", aud, Duration::from_secs(120))
}

/// A tool call straight at the vehicle, carrying a valid identity token (the vehicle refuses callers without one).
fn tool(env: &Env, name: &str) -> Result<String> {
    let (status, v) = mcp_post(env, Some(&identity_jwt(CAP)?), name)?;
    ensure!(status == 200, "tools/call {name} answered {status}: {v}");
    v["result"]["content"][0]["text"]
        .as_str()
        .map(str::to_string)
        .with_context(|| format!("tool {name} returned no text: {v}"))
}

fn audit_high_water() -> Result<i64> {
    psql_scalar("SELECT coalesce(max(id), 0) FROM authz_audit")?
        .parse()
        .context("max(authz_audit.id)")
}

fn audit_count(after: i64, resource: &str, verdict: &str, reason_like: &str) -> Result<i64> {
    psql_scalar(&format!(
        "SELECT count(*) FROM authz_audit WHERE id > {after} AND resource = '{resource}' AND verdict = '{verdict}' AND reason LIKE '{reason_like}'"
    ))?
    .parse()
    .context("audit count")
}

/// One turn through a locally-run channel-http adapter that makes the model call the vehicle's tool; the final text.
fn drive_turn(tag: &str, tool_name: &str) -> Result<String> {
    drive_turn_within(tag, tool_name, Duration::from_secs(90))
}

/// `drive_turn` with a per-turn HTTP timeout (a NetworkPolicy deny drops packets: a hung dial must not outlive a wait budget).
fn drive_turn_within(tag: &str, tool_name: &str, timeout: Duration) -> Result<String> {
    let credential = seed_e2e_fixture_with_capability_and(
        CHANNEL,
        USER,
        &["capability:external", "llm:messages"],
        &[(CAP, ENDPOINT, &[])],
        &["--capability-uses", r#"external:{"llm":true}"#],
    )?;
    let cred_file = write_temp_credential(&format!("wi-{tag}"), &credential);
    let pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start(
        &channel_http_binary()?,
        &format!("http://127.0.0.1:{}", pf.local_port),
        CHANNEL,
        &cred_file,
    )?;
    let n = unique(tag);
    let resp = reqwest::blocking::Client::new()
        .post(format!("http://{}/message", adapter.http_addr))
        .json(&json!({"user": "e2e-user", "conversation": format!("conv-{n}"), "text": format!("CALL_TOOL:external__{tool_name}:{{}}"), "idempotency_key": format!("turn-{n}")}))
        .timeout(timeout)
        .send()
        .context("POST /message")?;
    let body = resp.text().context("SSE body")?;
    let done = parse_sse_events(&body)
        .into_iter()
        .last()
        .with_context(|| format!("no SSE events: {body}"))?;
    Ok(done["text"].as_str().unwrap_or_default().to_string())
}

fn pod_identity() -> Result<(String, String)> {
    let name = kubectl(&[
        "-n",
        EXT_NS,
        "get",
        "pod",
        "-l",
        "app=capability-external",
        "-o",
        "jsonpath={.items[0].metadata.name}",
    ])?;
    let uid = kubectl(&[
        "-n",
        EXT_NS,
        "get",
        "pod",
        &name,
        "-o",
        "jsonpath={.metadata.uid}",
    ])?;
    Ok((name, uid))
}

fn create_token(extra: &[&str]) -> Result<String> {
    let mut args = vec!["create", "token", SA, "-n", EXT_NS];
    args.extend_from_slice(extra);
    Ok(kubectl(&args)?.trim().to_string())
}

fn token_json(env: &Env, token: &str) -> Result<(u16, Value)> {
    exchange_via_broker(env.broker_pf.local_port, token)
}

// ---------- 1 + 2: reach, restricted-dns, the happy path ----------

#[test]
fn a_turn_reaches_a_capability_in_another_namespace_and_its_llm_use_is_billed_to_the_service_principal(
) -> Result<()> {
    let env = env()?;
    let before_calls = fake_llm_call_list(env.fake_llm_pf.local_port)?.len();
    let high = audit_high_water()?;
    // env() refilled the bucket to capacity, so a decrease is observable (the refill rate is far too slow to mask one token).
    let bucket_before = llm_bucket_tokens()?;
    // Forget any token cached from an earlier test so THIS turn performs (and audits) the exchange.
    ensure!(tool(&env, "reset_cache")? == "reset_cache ok");
    let text = drive_turn("happy", "llm_as_service")?;
    // Only possible through the label clause, the capability's ingress rule and restricted-dns serving ANOTHER namespace's
    // FQDN (the coordinator's dnsConfig has no other resolver).
    ensure!(
        text.contains("exchange=200 llm=200"),
        "the turn did not reach the capability / the exchange failed: {text}"
    );
    let calls = fake_llm_call_list(env.fake_llm_pf.local_port)?;
    ensure!(
        calls.len() == before_calls + MODEL_CALLS_PER_TURN + 1,
        "turn call, nested call, turn call: {} -> {}",
        before_calls,
        calls.len()
    );
    ensure!(
        audit_count(high, "service-token:external", "allow", "exchanged")? == 1,
        "one exchange audit row"
    );
    let llm_rows = psql_scalar(&format!("SELECT count(*) FROM authz_audit WHERE id > {high} AND resource = 'llm:messages' AND verdict = 'allow' AND via = 'capability:external' AND principal = {SVC_PRINCIPAL}"))?;
    ensure!(
        llm_rows == "1",
        "billed to svc:external via capability:external: {llm_rows}"
    );
    let bucket_after = llm_bucket_tokens()?;
    ensure!(
        bucket_after < bucket_before,
        "the service principal's bucket decreased: {bucket_before} -> {bucket_after}"
    );
    Ok(())
}

// ---------- 3 + 4: what the exchange refuses ----------

#[test]
fn a_token_that_is_not_pod_bound_or_has_the_wrong_audience_or_names_another_serviceaccount_is_refused(
) -> Result<()> {
    let env = env()?;
    let (pod, uid) = pod_identity()?;
    let high = audit_high_water()?;
    // Not pod-bound: a plain `create token` has no pod-name claim.
    let unbound = create_token(&["--audience", "kubeclaw", "--duration", "10m"])?;
    let (s, body) = token_json(&env, &unbound)?;
    ensure!(
        s == 401 && body.to_string().contains("invalid_workload_token"),
        "not pod-bound -> 401: {s} {body}"
    );
    // Positive control: the SAME command bound to the running Pod exchanges.
    let bound = create_token(&[
        "--audience",
        "kubeclaw",
        "--duration",
        "10m",
        "--bound-object-kind",
        "Pod",
        "--bound-object-name",
        &pod,
        "--bound-object-uid",
        &uid,
    ])?;
    let (s, body) = token_json(&env, &bound)?;
    ensure!(
        s == 200 && body["token"].is_string(),
        "pod-bound control: {s} {body}"
    );
    // Wrong audience (pod-bound, so only the audience differs).
    let wrong_aud = create_token(&[
        "--audience",
        "other",
        "--duration",
        "10m",
        "--bound-object-kind",
        "Pod",
        "--bound-object-name",
        &pod,
        "--bound-object-uid",
        &uid,
    ])?;
    ensure!(
        token_json(&env, &wrong_aud)?.0 == 401,
        "wrong audience -> 401"
    );
    // Another ServiceAccount in the namespace, registered by nobody. Kubernetes only binds a token to a Pod that runs
    // as that same ServiceAccount, so a minimal pod running as `stranger` carries the binding (it need not start).
    let _ = kubectl(&["-n", EXT_NS, "create", "serviceaccount", "stranger"]);
    let delete_stranger_pod = || {
        let _ = kubectl(&[
            "-n",
            EXT_NS,
            "delete",
            "pod",
            "stranger-pod",
            "--ignore-not-found",
            "--wait=false",
        ]);
    };
    delete_stranger_pod();
    let overrides =
        r#"{"spec":{"serviceAccountName":"stranger","automountServiceAccountToken":false}}"#;
    let stranger_result = (|| -> Result<String> {
        kubectl(&[
            "-n",
            EXT_NS,
            "run",
            "stranger-pod",
            "--image=registry.k8s.io/pause:3.10.1",
            "--image-pull-policy=IfNotPresent",
            "--restart=Never",
            &format!("--overrides={overrides}"),
        ])?;
        let suid = kubectl(&[
            "-n",
            EXT_NS,
            "get",
            "pod",
            "stranger-pod",
            "-o",
            "jsonpath={.metadata.uid}",
        ])?;
        Ok(kubectl(&[
            "create",
            "token",
            "stranger",
            "-n",
            EXT_NS,
            "--audience",
            "kubeclaw",
            "--duration",
            "10m",
            "--bound-object-kind",
            "Pod",
            "--bound-object-name",
            "stranger-pod",
            "--bound-object-uid",
            suid.trim(),
        ])?
        .trim()
        .to_string())
    })();
    delete_stranger_pod();
    let stranger = stranger_result?;
    ensure!(token_json(&env, &stranger)?.0 == 401, "unknown SA -> 401");
    // The causes live in the audit rows (unverified rows are limited to one per minute per (resource, reason): poll while
    // re-issuing the refusal so a row written in the last minute by an earlier run cannot hide this one).
    for (resource, like, token) in [
        ("service-token:external", "review_not_pod_bound%", &unbound),
        ("service-token:unknown", "precheck_audience", &wrong_aud),
        (
            "service-token:unknown",
            "precheck_unregistered_workload",
            &stranger,
        ),
    ] {
        wait_until(
            &format!("audit row {like}"),
            Duration::from_secs(80),
            Duration::from_secs(10),
            || {
                let _ = token_json(&env, token)?;
                Ok((audit_count(high, resource, "deny", like)? >= 1).then_some(()))
            },
            || {
                format!("rows since {high}: {:?}", psql_scalar(&format!("SELECT string_agg(resource || '/' || reason, ', ') FROM authz_audit WHERE id > {high}")))
            },
        )?;
    }
    Ok(())
}

// ---------- 5 + 6 + 12: rotate and disable through the pod's own projected token ----------

#[test]
fn rotate_revokes_an_exchanged_token_and_disable_refuses_it_and_enable_restores_the_pod(
) -> Result<()> {
    let env = env()?;
    ensure!(
        tool(&env, "hold")? == "hold exchange=200",
        "the pod's own projected token exchanges"
    );
    ensure!(tool(&env, "use_held")? == "use_held llm=200");
    let (ok, out, err) = cli_raw(&env.admin, &["capability", "service-token", "rotate", CAP])?;
    ensure!(ok, "rotate failed: {err}");
    ensure!(
        out.starts_with("rotated svc:external to epoch ") && !out.contains('.'),
        "the CLI prints the notice and no token: {out:?}"
    );
    ensure!(
        tool(&env, "use_held")? == "use_held llm=401 token_revoked",
        "T1 is revoked"
    );
    ensure!(
        tool(&env, "hold")? == "hold exchange=200",
        "a fresh exchange (T2) works"
    );
    ensure!(tool(&env, "use_held")? == "use_held llm=200");
    // Disable: the held token and a new exchange are both refused; enable restores. Re-enable BEFORE propagating any
    // error from the probes, so a failure cannot leave svc:external disabled.
    cli(&env.admin, &["user", "disable", "svc:external"])?;
    let disabled = (|| -> Result<(String, String)> {
        Ok((tool(&env, "use_held")?, tool(&env, "exchange")?))
    })();
    let enabled = cli(&env.admin, &["user", "enable", "svc:external"]);
    let disabled = disabled?;
    enabled.context("re-enabling svc:external")?;
    ensure!(
        disabled.0 == "use_held llm=403 principal_disabled",
        "{disabled:?}"
    );
    ensure!(
        disabled.1 == "exchange=403 principal_disabled",
        "{disabled:?}"
    );
    ensure!(tool(&env, "exchange")? == "exchange=200", "enabled again");
    Ok(())
}

// ---------- 7 + 8 + 9: registration ----------

#[test]
fn mint_is_refused_a_duplicate_pair_is_409_and_a_wrong_namespace_endpoint_is_400() -> Result<()> {
    let env = env()?;
    let (ok, _, err) = cli_raw(&env.admin, &["capability", "service-token", "mint", CAP])?;
    ensure!(
        !ok && err.contains("declares workload identity; obtain the service token by exchange"),
        "mint refused: {err}"
    );
    let dup = tmp_json(
        "dup",
        &manifest(
            "external2",
            &ENDPOINT.replace("capability-external", "external2"),
            Some((EXT_NS, SA)),
        ),
    );
    let (ok, _, err) = cli_raw(
        &env.admin,
        &[
            "registry",
            "put",
            "capability",
            "--file",
            dup.to_str().unwrap(),
        ],
    )?;
    ensure!(
        !ok && err.contains("already declared by another capability"),
        "duplicate pair -> 409: {err}"
    );
    let (ok, _, err) = cli_raw(
        &env.admin,
        &["registry", "get", "capability", "--name", "external2"],
    )?;
    ensure!(
        !ok && err.contains("no capability named `external2`"),
        "external2 was not stored (404): ok={ok} {err}"
    );
    let wrong = tmp_json(
        "wrong",
        &manifest(
            CAP,
            "http://capability-external.kubeclaw-e2e.svc.cluster.local:8080/mcp",
            Some((EXT_NS, SA)),
        ),
    );
    let (ok, _, err) = cli_raw(
        &env.admin,
        &[
            "registry",
            "put",
            "capability",
            "--file",
            wrong.to_str().unwrap(),
        ],
    )?;
    ensure!(
        !ok && err
            .contains("endpoint host must be exactly <service>.kubeclaw-e2e-ext.svc.cluster.local"),
        "wrong namespace -> 400: {err}"
    );
    ensure!(
        tool(&env, "exchange")? == "exchange=200",
        "the registered capability is untouched by the refused puts"
    );
    Ok(())
}

// ---------- 11: the network contract ----------

#[test]
fn the_namespace_label_opens_the_coordinators_egress_and_the_reference_policy_closes_direct_llm(
) -> Result<()> {
    let env = env()?;
    // (b) with the reference policy applied by this suite: the pod cannot reach the mock LLM directly, but the gateway
    // route works. Without the policy a namespace that allows egress could call a provider with a key it brings itself
    // (risk 215) -- this assertion is the policy's, not the platform's.
    ensure!(tool(&env, "direct_llm")? == "direct_llm could not connect");
    ensure!(tool(&env, "llm_as_service")? == "exchange=200 llm=200");
    // (a) a turn reaches the capability now (the baseline that makes the absence below mean something) ...
    let baseline = drive_turn("baseline", "llm_as_service")?;
    ensure!(
        baseline.contains("exchange=200"),
        "baseline turn did not reach the capability: {baseline}"
    );
    // ... remove the label: the coordinator can no longer dial the capability (poll for Cilium propagation). The positive
    // signal is the documented one: the capability is omitted from the turn's tool list, so the model's call to its tool
    // is answered "unknown tool <name>". A transport error or a timeout of one sample (a NetworkPolicy deny drops
    // packets) is a sample, not an abort; each turn is bounded below the wait budget.
    kubectl(&[
        "label",
        "namespace",
        EXT_NS,
        "kubeclaw.io/capability-namespace-",
    ])?;
    let last = std::cell::RefCell::new(String::from("no sample yet"));
    let gone = wait_until(
        "the capability to become undialable (its tool omitted from the turn)",
        Duration::from_secs(150),
        Duration::from_secs(5),
        || match drive_turn_within("nolabel", "llm_as_service", Duration::from_secs(25)) {
            Ok(text) => {
                let omitted = text.contains("unknown tool")
                    && text.contains("external__llm_as_service")
                    && !text.contains("exchange=");
                *last.borrow_mut() = format!("turn text: {text}");
                Ok(omitted.then_some(()))
            }
            Err(e) => {
                *last.borrow_mut() = format!("sample error: {e:#}");
                Ok(None)
            }
        },
        || last.borrow().clone(),
    );
    // Restore the label whatever happened, then propagate.
    let restored = kubectl(&[
        "label",
        "namespace",
        EXT_NS,
        "kubeclaw.io/capability-namespace=true",
        "--overwrite",
    ]);
    gone?;
    restored?;
    // ... and restoring it brings the tool back (the positive control for the absence above).
    let last = std::cell::RefCell::new(String::from("no sample yet"));
    wait_until(
        "the capability to be dialable again",
        Duration::from_secs(150),
        Duration::from_secs(5),
        || match drive_turn_within("relabel", "llm_as_service", Duration::from_secs(25)) {
            Ok(text) => {
                *last.borrow_mut() = format!("turn text: {text}");
                Ok(text.contains("exchange=200").then_some(()))
            }
            Err(e) => {
                *last.borrow_mut() = format!("sample error: {e:#}");
                Ok(None)
            }
        },
        || last.borrow().clone(),
    )?;
    Ok(())
}

// ---------- 10 (it changes the registration; Rust runs the file's tests alphabetically, so it is NOT last, which is harmless:
// every test's `env()` re-puts the workload manifest and this test restores it) ----------

#[test]
fn removing_workload_refuses_the_exchange_revokes_issued_tokens_and_reenables_mint() -> Result<()> {
    let env = env()?;
    ensure!(tool(&env, "hold")? == "hold exchange=200");
    let high = audit_high_water()?;
    let legacy = tmp_json("legacy", &manifest(CAP, ENDPOINT, None));
    cli(
        &env.admin,
        &[
            "registry",
            "put",
            "capability",
            "--file",
            legacy.to_str().unwrap(),
        ],
    )?;
    // Everything measured after the legacy put is captured as a Result and propagated only AFTER the workload
    // registration is restored (the other tests re-register anyway).
    let measured = (|| -> Result<()> {
        let held = tool(&env, "use_held")?;
        ensure!(
            held == "use_held llm=401 token_revoked",
            "an earlier exchanged token is revoked: {held}"
        );
        let fresh = tool(&env, "exchange")?;
        ensure!(
            fresh.starts_with("exchange=401 invalid_workload_token"),
            "the exchange is refused: {fresh}"
        );
        // The cause is in the audit (unverified rows are limited to one per minute per (resource, reason): re-issue the
        // refusal while polling). Either the mapping is gone or the precheck found the pair unregistered.
        wait_until(
            "the mapping_missing / precheck audit row for the removed workload",
            Duration::from_secs(80),
            Duration::from_secs(10),
            || {
                let _ = tool(&env, "exchange")?;
                let n = audit_count(high, "service-token:unknown", "deny", "mapping_missing%")?
                    + audit_count(
                        high,
                        "service-token:unknown",
                        "deny",
                        "precheck_unregistered_workload%",
                    )?;
                Ok((n >= 1).then_some(()))
            },
            || {
                format!("rows since {high}: {:?}", psql_scalar(&format!("SELECT string_agg(resource || '/' || reason, ', ') FROM authz_audit WHERE id > {high}")))
            },
        )?;
        // Mint works again: the capability is a manual-token one once more (a token comes back on stdout).
        let (ok, out, err) = cli_raw(&env.admin, &["capability", "service-token", "mint", CAP])?;
        ensure!(
            ok && is_jwt_shaped(&out),
            "mint after removing workload must print a JWT-shaped service token: ok={ok} err={err}"
        );
        Ok(())
    })();
    let file = tmp_json("manifest", &external_manifest());
    let restored = cli(
        &env.admin,
        &[
            "registry",
            "put",
            "capability",
            "--file",
            file.to_str().unwrap(),
        ],
    );
    measured?;
    restored.context("restoring the workload registration")?;
    Ok(())
}

// ---------- the vehicle verifies the coordinator's identity token (author guide 5b): the cross-namespace identity path ----------

#[test]
fn the_vehicle_refuses_an_mcp_call_without_a_valid_identity_token_while_the_coordinators_succeeds(
) -> Result<()> {
    let env = env()?;
    // Positive controls: a call carrying a broker-signed token for this capability works, and so does a real turn
    // (the coordinator's own call through the cross-namespace path).
    let (status, _) = mcp_post(&env, Some(&identity_jwt(CAP)?), "reset_cache")?;
    ensure!(status == 200, "valid identity JWT: {status}");
    let turn = drive_turn("idauth", "llm_as_service")?;
    ensure!(
        turn.contains("exchange=200"),
        "the coordinator's own call reaches the verified vehicle: {turn}"
    );
    // Refusals: no header, garbage, a token for another audience (positive control above: same signer, aud differs).
    let (s, body) = mcp_post(&env, None, "exchange")?;
    ensure!(s == 401, "no identity token -> 401: {s} {body}");
    let (s, body) = mcp_post(&env, Some("not.a.jwt"), "exchange")?;
    ensure!(s == 401, "garbage token -> 401: {s} {body}");
    let (s, body) = mcp_post(&env, Some(&identity_jwt("someone-else")?), "exchange")?;
    ensure!(s == 401, "token for another audience -> 401: {s} {body}");
    Ok(())
}

#[test]
fn zz_teardown_deletes_the_capability_namespace() -> Result<()> {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let _ = kubectl(&[
        "delete",
        "namespace",
        EXT_NS,
        "--ignore-not-found",
        "--wait=false",
    ]);
    Ok(())
}

// e2e/tests/principal_lifecycle.rs
//
// #99 end to end: the real capability-echo declares the three lifecycle hooks; disabling, enabling, disabling and erasing a fresh
// user through the real admin API makes the real coordinator's outbox worker deliver `disabled`, `enabled`, `disabled`, `erased`
// to it, in that order and with distinct event ids; enabling the erased user is `409 user_erased`.
//
// Needs a cluster from `cd e2e && ./cluster-up.sh` with the capability-echo image rebuilt from this branch (`e2e/build-images.sh`)
// and e2e/manifests/capability-echo.yaml applied; run with `--test-threads=1`.
mod support;

use std::io::Write;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use support::*;

const CAPABILITY_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";
const HOOKS: [&str; 3] = [
    "kubeclaw/on_principal_disabled",
    "kubeclaw/on_principal_enabled",
    "kubeclaw/on_principal_erased",
];
const ADMIN_USER: &str = "lc-admin";
const ADMIN_PW: &str = "lc-admin-pw-e2e";

/// Best-effort teardown on Drop: the test users, their outbox rows, and echo's hooks back to what they were.
struct Cleanup {
    usernames: Vec<String>,
    /// echo's `hooks` as it was before this test (Postgres array text), restored on Drop; other suites may have registered it with turn hooks.
    echo_hooks: String,
}
impl Drop for Cleanup {
    fn drop(&mut self) {
        for u in &self.usernames {
            let _ = psql_scalar(&format!(
                "DELETE FROM principal_lifecycle_outbox WHERE principal IN (SELECT id FROM \"user\" WHERE username = '{u}')"
            ));
            let _ = psql_scalar(&format!("DELETE FROM \"user\" WHERE username = '{u}'"));
        }
        let _ = psql_scalar(&format!(
            "UPDATE capability_manifest SET hooks = '{}' WHERE name = 'echo'",
            self.echo_hooks.replace('\'', "''")
        ));
    }
}

fn write_credential_file(name: &str, credential: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!(
        "kubeclaw-e2e-lifecycle-credential-{name}-{}",
        std::process::id()
    ));
    let mut f = std::fs::File::create(&path).expect("create credential temp file");
    f.write_all(credential.as_bytes())
        .expect("write credential");
    path
}

/// POST /admin/users/<u>/<action> with the admin bearer; the status and the JSON body (`null` when not JSON).
fn admin_post(
    http: &reqwest::blocking::Client,
    addr: &str,
    token: &str,
    user: &str,
    action: &str,
) -> Result<(u16, Value)> {
    let resp = http
        .post(format!("{addr}/admin/users/{user}/{action}"))
        .bearer_auth(token)
        .timeout(Duration::from_secs(120))
        .send()
        .with_context(|| format!("POST {action} {user}"))?;
    let status = resp.status().as_u16();
    let body = resp.text().unwrap_or_default();
    Ok((status, serde_json::from_str(&body).unwrap_or(Value::Null)))
}

/// The capability's recorded lifecycle events, read through a normal turn that calls `echo__lifecycle_events` (a lifecycle token
/// cannot call that tool; a user's turn token can).
fn recorded_events(
    http: &reqwest::blocking::Client,
    adapter_addr: &str,
    key: &str,
) -> Result<Vec<Value>> {
    let resp = http
        .post(format!("http://{adapter_addr}/message"))
        .json(&json!({
            "user": "e2e-user", "conversation": format!("conv-{key}"),
            "text": "CALL_TOOL:echo__lifecycle_events:{}", "idempotency_key": key
        }))
        .timeout(Duration::from_secs(60))
        .send()
        .context("POST /message")?;
    let body = resp.text().context("reading SSE body")?;
    let events = parse_sse_events(&body);
    let done = events.last().context("no SSE events at all")?;
    let text = done["text"]
        .as_str()
        .with_context(|| format!("no text in {done:?}"))?;
    let (start, end) = (
        text.find('[').context("no '[' in the tool output")?,
        text.rfind(']').context("no ']'")?,
    );
    serde_json::from_str(&text[start..=end])
        .with_context(|| format!("tool output was not a JSON array: {text}"))
}

fn events_for(all: &[Value], principal: &str) -> Vec<Value> {
    all.iter()
        .filter(|e| e["principal"] == principal)
        .cloned()
        .collect()
}

#[test]
fn disable_enable_disable_erase_reach_the_capability_in_order_and_an_erased_user_cannot_be_enabled(
) -> Result<()> {
    ensure_control_plane()?;
    let pid = std::process::id();
    let reader = format!("lc-reader-{pid}");
    let subject = format!("lc-subject-{pid}");
    // Capture echo's current hooks BEFORE seeding re-registers it; an absent row reads as empty and restores to `{}`.
    let echo_hooks =
        psql_scalar("SELECT hooks::text FROM capability_manifest WHERE name = 'echo'")?;
    let echo_hooks = if echo_hooks.is_empty() {
        "{}".to_string()
    } else {
        echo_hooks
    };
    let _cleanup = Cleanup {
        usernames: vec![reader.clone(), subject.clone()],
        echo_hooks,
    };

    if wait_for_deployment("capability-echo", Duration::from_secs(90)) != RolloutOutcome::Ready {
        bail!("HARNESS_BROKEN: deployment/capability-echo never became Ready (image rebuilt from this branch? manifest applied?)");
    }
    // A reader user whose turns may call echo, and the capability registered with the three lifecycle hooks.
    let credential = seed_e2e_fixture_with_capability(
        &format!("http-e2e-lc-{pid}"),
        &reader,
        &["capability:echo"],
        &[("echo", CAPABILITY_ENDPOINT, &HOOKS)],
    )?;
    let credential_file = write_credential_file("lc", &credential);
    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start(
        &binary,
        &format!("http://127.0.0.1:{}", coord_pf.local_port),
        &format!("http-e2e-lc-{pid}"),
        &credential_file,
    )?;
    let http = reqwest::blocking::Client::new();

    // The subject: a fresh human with no grants (so the admin dominates it). The CTE keeps psql's command tag out of the output.
    let principal = psql_scalar(&format!(
        "WITH i AS (INSERT INTO \"user\" (username, status) VALUES ('{subject}', 'active') RETURNING id) SELECT id FROM i"
    ))?;
    assert_eq!(principal.len(), 36, "a uuid: {principal}");

    let admin = admin_session(ADMIN_USER, ADMIN_PW)?;
    let poll = std::sync::atomic::AtomicUsize::new(0);
    let wait_for = |want: usize, key: &str| -> Result<Vec<Value>> {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            // a fresh idempotency key and conversation per poll, or the channel de-duplicates the turn
            let n = poll.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mine = events_for(
                &recorded_events(&http, &adapter.http_addr, &format!("{key}-{n}"))?,
                &principal,
            );
            // at-least-once: keep the first occurrence of each event_id
            let mut seen = std::collections::HashSet::new();
            let mine: Vec<Value> = mine
                .into_iter()
                .filter(|e| seen.insert(e["event_id"].as_str().unwrap_or_default().to_string()))
                .collect();
            if mine.len() >= want {
                return Ok(mine);
            }
            if Instant::now() >= deadline {
                bail!(
                    "only {} of {want} lifecycle events arrived within 30 s: {mine:?}",
                    mine.len()
                );
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    };

    // 1. disable -> `disabled` arrives
    let (s, body) = admin_post(&http, &admin.addr, &admin.token, &subject, "disable")?;
    assert_eq!(s, 200, "{body}");
    let first = wait_for(1, &format!("lc-a-{pid}"))?;
    assert_eq!(first[0]["event"], "disabled");

    // 2. enable, disable, erase back to back (the order must hold without waiting in between)
    for action in ["enable", "disable", "erase"] {
        let (s, body) = admin_post(&http, &admin.addr, &admin.token, &subject, action)?;
        assert_eq!(s, 200, "{action}: {body}");
    }
    let all = wait_for(4, &format!("lc-b-{pid}"))?;
    let order: Vec<&str> = all.iter().map(|e| e["event"].as_str().unwrap()).collect();
    assert_eq!(
        order,
        vec!["disabled", "enabled", "disabled", "erased"],
        "{all:?}"
    );
    let ids: std::collections::HashSet<&str> = all
        .iter()
        .map(|e| e["event_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids.len(), 4, "four distinct event ids: {all:?}");

    // The outbox agrees: four rows, all delivered, none given up. Scoped to echo: any other capability
    // registered on the shared cluster with lifecycle hooks gets its own rows for the same events. Echo logs on receipt; the coordinator marks the row and writes the
    // audit row afterwards in one transaction, so poll both until they settle.
    let delivered_sql = format!(
        "SELECT count(*) FROM principal_lifecycle_outbox WHERE principal = '{principal}' AND capability = 'echo' AND delivered_at IS NOT NULL AND gave_up_at IS NULL"
    );
    let audited_sql = format!(
        "SELECT count(*) FROM authz_audit WHERE principal = '{principal}' AND resource = 'capability:echo' AND via = 'lifecycle' AND reason LIKE '%outcome=delivered%'"
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    let (delivered, audited) = loop {
        let d = psql_scalar(&delivered_sql)?;
        let a = psql_scalar(&audited_sql)?;
        if (d == "4" && a == "4") || Instant::now() >= deadline {
            break (d, a);
        }
        std::thread::sleep(Duration::from_secs(1));
    };
    assert_eq!(delivered, "4", "delivered outbox rows (audited={audited})");
    assert_eq!(
        audited, "4",
        "one audit row per delivered event (delivered={delivered})"
    );

    // 3. an erased user cannot be re-enabled
    let (s, body) = admin_post(&http, &admin.addr, &admin.token, &subject, "enable")?;
    assert_eq!(s, 409, "{body}");
    assert_eq!(body["code"], "user_erased", "{body}");
    assert_eq!(
        psql_scalar(&format!(
            "SELECT status FROM \"user\" WHERE id = '{principal}'"
        ))?,
        "disabled"
    );
    // and the refusal queued nothing
    assert_eq!(
        psql_scalar(&format!(
            "SELECT count(*) FROM principal_lifecycle_outbox WHERE principal = '{principal}' AND capability = 'echo'"
        ))?,
        "4"
    );
    Ok(())
}

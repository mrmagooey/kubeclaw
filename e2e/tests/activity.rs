// e2e/tests/activity.rs
//
// Activity (docs/specs/2026-11-27-v2-activity.md, cycle C1): the live, signed-in view of turns on the admin listener
// (`/v1/activity/turns`, `/v1/activity/turns/:turn_id`, `/v1/activity/events`) against the real cluster and the real
// `reference/channel-http`. fake-llm scripts the model: `CALL_TOOL:http_get:{...}` makes the turn call the registry tool;
// a subagent run's task text is its own script (`kubeclaw-subagent-v1`), as in subagents.rs.
//
// One test function runs the scenarios in sequence on one instance: (a) the owner's stream sees turn.started, model.started/
// finished, tool.started/finished and turn.ended (completed) with no `arguments_json` while `activity_detail` is off; (b) a
// second user sees nothing of the turn on a stream and gets 404 `not_found` on `GET /v1/activity/turns/<id>`; (c) an admin
// holding `admin:turns` sees it at status level; (d) after `output.activity_detail: true` on the instance, a new turn shows the
// owner and the admin `arguments_json` / `result_text` and `authz_audit` holds exactly one `activity:turn:<id>` row; (e) a
// foreground subagent run's inner `tool.started` carries its `run_id`; (f) `Last-Event-ID` after a reconnect replays what the
// client missed with no duplicate ids; (g) an API key gets 403 `session_required`.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` (or cluster-refresh.sh) built from this branch and `--test-threads=1`.
mod support;

use std::collections::HashSet;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use support::*;

static SERIAL: Mutex<()> = Mutex::new(());

const INSTANCE: &str = "act-http";
const OWNER: &str = "act-owner";
const OWNER_PW: &str = "activity-owner-password-1";
const OTHER: &str = "act-other";
const OTHER_PW: &str = "activity-other-password-1";
const WATCHER: &str = "act-watcher";
const WATCHER_PW: &str = "activity-watcher-password-1";
const ROLE: &str = "act-turn-watcher";
const ADMIN: &str = "activity-admin";
const ADMIN_PW: &str = "activity-admin-pw-1";
const NATIVE_USER: &str = "e2e-user";
const BUDGET: Duration = Duration::from_secs(90);
const GET_CALL: &str = "CALL_TOOL:http_get:{\"path\":\"/get\"}";

struct Cleanup;

impl Cleanup {
    fn sweep() {
        for sql in [
            format!("UPDATE channel_instance SET output = '{{}}'::jsonb WHERE id = '{INSTANCE}'"),
            format!("DELETE FROM conversation WHERE channel_instance_id = '{INSTANCE}'"),
            format!("DELETE FROM role WHERE name = '{ROLE}'"),
            format!("DELETE FROM \"user\" WHERE username IN ('{OTHER}', '{WATCHER}')"),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("activity cleanup failed ({sql}): {e:#}");
            }
        }
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        Cleanup::sweep();
    }
}

fn authenticate(addr: &str, user: &str, pw: &str) -> Result<String> {
    let resp = reqwest::blocking::Client::new()
        .post(format!("{addr}/authenticate"))
        .json(&json!({"type": "local", "username": user, "password": pw}))
        .timeout(Duration::from_secs(30))
        .send()
        .context("POST /authenticate")?;
    ensure!(
        resp.status().is_success(),
        "login as {user}: HTTP {}",
        resp.status()
    );
    Ok(resp.json::<Value>()?["token"]
        .as_str()
        .context("no token in /authenticate")?
        .to_string())
}

/// `GET /v1/activity/events` as `token`, optionally resuming after `last_event_id`.
fn open_stream(addr: &str, token: &str, last_event_id: Option<&str>) -> SseCollector {
    let mut req = reqwest::blocking::Client::new()
        .get(format!("{addr}/v1/activity/events"))
        .bearer_auth(token)
        .timeout(Duration::from_secs(900));
    if let Some(id) = last_event_id {
        req = req.header("Last-Event-ID", id);
    }
    SseCollector::start(req)
}

fn get(addr: &str, token: &str, path: &str) -> Result<(u16, Value)> {
    let resp = reqwest::blocking::Client::new()
        .get(format!("{addr}{path}"))
        .bearer_auth(token)
        .timeout(Duration::from_secs(30))
        .send()
        .with_context(|| format!("GET {path}"))?;
    let status = resp.status().as_u16();
    Ok((status, resp.json().unwrap_or(Value::Null)))
}

/// The stream's events of one turn (envelope objects), oldest first.
fn turn_events(sse: &SseCollector, turn: &str) -> Vec<Value> {
    sse.events()
        .into_iter()
        .map(|(_, d)| d)
        .filter(|d| d["turn_id"] == turn)
        .collect()
}

fn kinds(events: &[Value]) -> Vec<&str> {
    events.iter().filter_map(|e| e["kind"].as_str()).collect()
}

/// Waits for `turn.started` of the conversation `conv` and returns the turn id.
fn wait_turn_started(sse: &SseCollector, conv: &str) -> Result<String> {
    wait_until(
        "turn.started of the conversation",
        BUDGET,
        Duration::from_millis(200),
        || {
            Ok(sse
                .events()
                .into_iter()
                .find(|(n, d)| n == "turn.started" && d["turn"]["conversation_ref"] == conv)
                .and_then(|(_, d)| d["turn_id"].as_str().map(str::to_string)))
        },
        || {
            format!(
                "{:?} (closed: {}, status: {:?})",
                sse.events(),
                sse.is_closed(),
                sse.status()
            )
        },
    )
}

fn wait_kind(sse: &SseCollector, turn: &str, kind: &str) -> Result<Value> {
    wait_until(
        &format!("{kind} of turn {turn}"),
        BUDGET,
        Duration::from_millis(200),
        || {
            Ok(turn_events(sse, turn)
                .into_iter()
                .find(|e| e["kind"] == kind))
        },
        || format!("{:?}", sse.events()),
    )
}

fn audit_rows(turn: &str) -> Result<i64> {
    psql_scalar(&format!(
        "SELECT count(*) FROM authz_audit WHERE resource = 'activity:turn:{turn}' AND verb = 'read' AND verdict = 'allow'"
    ))?
    .parse()
    .context("audit count")
}

fn put_output(admin: &AdminSession, output: Value) -> Result<()> {
    let mut body = admin.json(&["channel-instance", "get", INSTANCE])?;
    body.as_object_mut()
        .context("the instance is not an object")?
        .insert("output".into(), output);
    let path = std::env::temp_dir().join(format!("{}.json", unique("activity")));
    std::fs::write(&path, serde_json::to_vec(&body)?)?;
    let res = run_admin_cli(
        &admin.binary,
        &admin.addr,
        &[
            "channel-instance",
            "put",
            "--file",
            path.to_str().unwrap(),
            "--token",
            &admin.token,
        ],
        None,
    );
    let _ = std::fs::remove_file(&path);
    let (ok, _, err) = res?;
    ensure!(ok, "channel-instance put: {err}");
    Ok(())
}

#[test]
fn activity_api_shows_turns_to_owner_and_admin_only() -> Result<()> {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    ensure_control_plane()?;
    let _ring = shared_ring();
    Cleanup::sweep();
    let _cleanup = Cleanup;

    let grants = ["tool:kubeclaw/run_agent", "agent:general", "tool:http_get"];
    let credential = seed_e2e_fixture_with_capability_and(
        INSTANCE,
        OWNER,
        &grants,
        &[],
        &[
            "--grant-tool",
            "http_get",
            "--register-tool",
            "http_get:tool-http-get:e2e:echo-passthrough",
        ],
    )?;
    let credential_file = write_temp_credential("activity", &credential);
    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start(
        &binary,
        &format!("http://127.0.0.1:{}", coord_pf.local_port),
        INSTANCE,
        &credential_file,
    )?;

    let admin = admin_session(ADMIN, ADMIN_PW)?;
    let addr = admin.addr.clone();
    let cli =
        |args: &[&str], stdin: Option<&str>| run_admin_cli(&admin.binary, &admin.addr, args, stdin);
    let tok = admin.token.as_str();

    // Owner: the fixture principal with a local password. Other: a user with no grants. Watcher: `read admin:turns`.
    let (ok, _, err) = cli(
        &["user", "set-password", "--username", OWNER, "--token", tok],
        Some(&format!("{OWNER_PW}\n")),
    )?;
    ensure!(ok, "set-password for {OWNER}: {err}");
    for (u, pw) in [(OTHER, OTHER_PW), (WATCHER, WATCHER_PW)] {
        let (ok, _, err) = cli(
            &[
                "user",
                "create",
                "--username",
                u,
                "--password-stdin",
                "--token",
                tok,
            ],
            Some(&format!("{pw}\n")),
        )?;
        ensure!(ok, "user create {u}: {err}");
    }
    let role = std::env::temp_dir().join(format!("{ROLE}-{}.json", std::process::id()));
    std::fs::write(
        &role,
        json!({"permissions": [{"verb": "read", "resource": "admin:turns"}]}).to_string(),
    )?;
    let (ok, _, err) = cli(
        &[
            "role",
            "put",
            ROLE,
            "--file",
            role.to_str().unwrap(),
            "--token",
            tok,
        ],
        None,
    )?;
    let _ = std::fs::remove_file(&role);
    ensure!(ok, "role put: {err}");
    let (ok, _, err) = cli(
        &[
            "binding",
            "create",
            "--role",
            ROLE,
            "--subject-kind",
            "user",
            "--subject",
            WATCHER,
            "--token",
            tok,
        ],
        None,
    )?;
    ensure!(ok, "binding create: {err}");

    let owner_tok = authenticate(&addr, OWNER, OWNER_PW)?;
    let other_tok = authenticate(&addr, OTHER, OTHER_PW)?;
    let watcher_tok = authenticate(&addr, WATCHER, WATCHER_PW)?;

    let owner_sse = open_stream(&addr, &owner_tok, None);
    let other_sse = open_stream(&addr, &other_tok, None);
    let watcher_sse = open_stream(&addr, &watcher_tok, None);
    for (who, s) in [
        ("owner", &owner_sse),
        ("other", &other_sse),
        ("watcher", &watcher_sse),
    ] {
        s.wait_event("snapshot", 0, BUDGET)
            .with_context(|| format!("{who} stream snapshot"))?;
        ensure!(
            s.status() == Some(200),
            "{who} stream status {:?}",
            s.status()
        );
    }

    // (a) owner, status level.
    let conv_a = unique("act-conv");
    let h = adapter.say_in_background(NATIVE_USER, &conv_a, GET_CALL, &unique("act-key"));
    let turn_a = wait_turn_started(&owner_sse, &conv_a)?;
    wait_kind(&owner_sse, &turn_a, "turn.ended")?;
    h.join()
        .map_err(|_| anyhow::anyhow!("turn thread panicked"))??;
    let ev = turn_events(&owner_sse, &turn_a);
    let ks = kinds(&ev);
    for want in [
        "turn.started",
        "model.started",
        "model.finished",
        "tool.started",
        "tool.finished",
        "turn.ended",
    ] {
        ensure!(ks.contains(&want), "owner stream lacks {want}: {ks:?}");
    }
    let ended = ev.iter().find(|e| e["kind"] == "turn.ended").unwrap();
    ensure!(ended["outcome"] == "completed", "turn.ended: {ended}");
    let started = ev.iter().find(|e| e["kind"] == "tool.started").unwrap();
    ensure!(started["tool"] == "http_get", "tool.started: {started}");
    ensure!(
        started.get("arguments_json").is_none(),
        "arguments_json present with activity_detail off: {started}"
    );
    let finished = ev.iter().find(|e| e["kind"] == "tool.finished").unwrap();
    ensure!(
        finished.get("result_text").is_none() && finished["ok"] == true,
        "tool.finished: {finished}"
    );

    // (b) another user: nothing on the stream, 404 on the GET.
    ensure!(
        turn_events(&other_sse, &turn_a).is_empty(),
        "other user saw the turn: {:?}",
        other_sse.events()
    );
    let (status, body) = get(&addr, &other_tok, &format!("/v1/activity/turns/{turn_a}"))?;
    ensure!(
        status == 404 && body["code"] == "not_found",
        "other GET: HTTP {status} {body}"
    );
    let (status, body) = get(&addr, &other_tok, "/v1/activity/turns")?;
    ensure!(
        status == 200 && body["items"].as_array().is_some_and(|a| a.is_empty()),
        "other list: HTTP {status} {body}"
    );

    // (c) admin with `read admin:turns`: status level.
    wait_kind(&watcher_sse, &turn_a, "turn.ended")?;
    let w = turn_events(&watcher_sse, &turn_a);
    ensure!(
        kinds(&w).contains(&"tool.started"),
        "watcher stream: {:?}",
        kinds(&w)
    );
    ensure!(
        w.iter()
            .all(|e| e.get("arguments_json").is_none() && e.get("result_text").is_none()),
        "detail at status: {w:?}"
    );
    let (status, body) = get(&addr, &watcher_tok, &format!("/v1/activity/turns/{turn_a}"))?;
    ensure!(
        status == 200 && body["turn"]["level"] == "status",
        "watcher GET: HTTP {status} {body}"
    );
    ensure!(
        audit_rows(&turn_a)? == 0,
        "a status-level read must not be audited"
    );

    // (d) activity_detail on: new turns carry detail; the admin read is audited exactly once.
    put_output(&admin, json!({"activity_detail": true}))?;
    let conv_d = unique("act-conv");
    let h = adapter.say_in_background(NATIVE_USER, &conv_d, GET_CALL, &unique("act-key"));
    let turn_d = wait_turn_started(&owner_sse, &conv_d)?;
    wait_kind(&owner_sse, &turn_d, "turn.ended")?;
    h.join()
        .map_err(|_| anyhow::anyhow!("turn thread panicked"))??;
    for (who, s) in [("owner", &owner_sse), ("watcher", &watcher_sse)] {
        wait_kind(s, &turn_d, "turn.ended")?;
        let ev = turn_events(s, &turn_d);
        let ts = ev
            .iter()
            .find(|e| e["kind"] == "tool.started")
            .context("no tool.started")?;
        ensure!(
            ts["arguments_json"]
                .as_str()
                .is_some_and(|a| a.contains("/get")),
            "{who} lacks arguments_json: {ts}"
        );
        let tf = ev
            .iter()
            .find(|e| e["kind"] == "tool.finished")
            .context("no tool.finished")?;
        ensure!(
            tf["result_text"].as_str().is_some_and(|t| !t.is_empty()),
            "{who} lacks result_text: {tf}"
        );
    }
    ensure!(
        turn_events(&other_sse, &turn_d).is_empty(),
        "other user saw the detail turn"
    );
    let (status, body) = get(&addr, &watcher_tok, &format!("/v1/activity/turns/{turn_d}"))?;
    ensure!(
        status == 200 && body["turn"]["level"] == "detail",
        "watcher detail GET: HTTP {status} {body}"
    );
    let owner_get = get(&addr, &owner_tok, &format!("/v1/activity/turns/{turn_d}"))?;
    ensure!(owner_get.0 == 200, "owner GET: {owner_get:?}");
    ensure!(
        audit_rows(&turn_d)? == 1,
        "expected exactly one activity:turn audit row, got {}",
        audit_rows(&turn_d)?
    );
    ensure!(
        audit_rows(&turn_a)? == 0,
        "the status-level turn must stay unaudited"
    );

    // (e) a foreground subagent run: the inner tool call carries the run's id.
    let conv_e = unique("act-conv");
    let args = json!({"profile": "general", "task": "CALL_TOOL:http_get:{\"path\":\"/get?m=act-run-5521\"}"});
    let h = adapter.say_in_background(
        NATIVE_USER,
        &conv_e,
        &format!("CALL_TOOL:kubeclaw/run_agent:{args}"),
        &unique("act-key"),
    );
    let turn_e = wait_turn_started(&owner_sse, &conv_e)?;
    wait_kind(&owner_sse, &turn_e, "turn.ended")?;
    h.join()
        .map_err(|_| anyhow::anyhow!("turn thread panicked"))??;
    let ev = turn_events(&owner_sse, &turn_e);
    ensure!(
        kinds(&ev).contains(&"run.started"),
        "no run.started: {:?}",
        kinds(&ev)
    );
    let run_id = ev
        .iter()
        .find(|e| e["kind"] == "run.started")
        .and_then(|e| e["run"]["id"].as_str())
        .context("run.started run.id")?;
    let inner = ev
        .iter()
        .find(|e| e["kind"] == "tool.started" && e["run_id"] == run_id && e["tool"] == "http_get")
        .context("no inner tool.started tagged with the run_id")?;
    ensure!(
        inner["arguments_json"]
            .as_str()
            .is_some_and(|a| a.contains("act-run-5521")),
        "inner arguments: {inner}"
    );
    ensure!(
        kinds(&ev).contains(&"run.ended"),
        "no run.ended: {:?}",
        kinds(&ev)
    );

    // (f) Last-Event-ID resume after a reconnect: later events only, no duplicate ids, no snapshot or reset.
    let resume_from = ev
        .iter()
        .find(|e| e["kind"] == "run.started")
        .and_then(|e| e["id"].as_str())
        .unwrap()
        .to_string();
    let seq = |id: &str| {
        id.rsplit('-')
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0)
    };
    let resumed = open_stream(&addr, &owner_tok, Some(&resume_from));
    wait_until(
        "the resumed stream's replay",
        BUDGET,
        Duration::from_millis(200),
        || {
            Ok(turn_events(&resumed, &turn_e)
                .iter()
                .any(|e| e["kind"] == "turn.ended")
                .then_some(()))
        },
        || format!("{:?} (status {:?})", resumed.events(), resumed.status()),
    )?;
    let got = resumed.events();
    ensure!(
        resumed.status() == Some(200),
        "resume status {:?}",
        resumed.status()
    );
    ensure!(
        !got.iter().any(|(n, _)| n == "snapshot" || n == "reset"),
        "a valid Last-Event-ID must replay, not snapshot/reset: {:?}",
        got.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>()
    );
    let ids: Vec<&str> = got.iter().filter_map(|(_, d)| d["id"].as_str()).collect();
    let unique_ids: HashSet<&&str> = ids.iter().collect();
    ensure!(
        unique_ids.len() == ids.len(),
        "duplicate event ids on resume: {ids:?}"
    );
    ensure!(
        ids.iter().all(|i| seq(i) > seq(&resume_from)),
        "replay delivered an id at or before {resume_from}: {ids:?}"
    );
    ensure!(
        !ids.contains(&resume_from.as_str()),
        "the resume point itself was replayed"
    );
    let later = ev
        .iter()
        .filter(|e| seq(e["id"].as_str().unwrap_or("")) > seq(&resume_from))
        .count();
    let replayed = turn_events(&resumed, &turn_e).len();
    ensure!(
        replayed == later,
        "replayed {replayed} events of the turn, expected {later}"
    );

    // (g) an API key is refused: activity needs a signed-in session.
    let (ok, key, err) = cli(
        &[
            "api-key",
            "create",
            "--username",
            WATCHER,
            "--name",
            "act-e2e",
            "--token",
            tok,
        ],
        None,
    )?;
    ensure!(
        ok && key.starts_with("kcak_"),
        "api-key create: {err} {key}"
    );
    let (status, body) = get(&addr, &key, "/v1/activity/turns")?;
    ensure!(
        status == 403 && body["code"] == "session_required",
        "api key: HTTP {status} {body}"
    );
    Ok(())
}

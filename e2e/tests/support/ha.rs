// e2e/tests/support/ha.rs
//
// Shared pieces of the HA suite (`ha_failover.rs`, `ha_rolling.rs`, `ha_cross.rs`, `ha_adapters.rs`; coordinator HA R11, three active replicas on the HA profile):
// a host channel-http adapter attached straight to ONE pod, the foreground hold tool (`tool-slow:e2e` registered without
// `background`), turn-row reads and waits that survive a Postgres restart. Pod-level operations (pause, kill, SIGTERM, scale, logs,
// metrics) live in `replicas.rs`.
use std::collections::BTreeSet;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};

use super::replicas::port_forward_to_pod;
use super::*;

/// The channel-native identity every fixture links to its user (fixed by `seed-e2e-fixture`).
pub const NATIVE_USER: &str = "e2e-user";
pub const SLOW_IMAGE: &str = "tool-slow:e2e";
/// The foreground tool timeout the suite sets, longer than every hold.
pub const TOOL_TIMEOUT_SECONDS: u32 = 300;

/// One seeded http channel instance and its credential.
pub struct HaChannel {
    pub id: String,
    pub user: String,
    pub credential_file: std::path::PathBuf,
}

/// Seeds `id` for `user` with the hold tool `tool` (`tool-slow:e2e`, foreground) and `extra_tools` granted, and sets the tool's
/// timeout to [`TOOL_TIMEOUT_SECONDS`].
///
/// `seed-e2e-fixture` deletes and recreates the `user` row (its `identity` rows cascade), so seeding a second channel for the SAME
/// user unlinks the first: `e2e-user` on the first channel then resolves to the anonymous principal and its turns are refused
/// (`anonymous_no_bucket`). Several channels in one test go through [`seed_channels`], which gives each its own user.
pub fn seed_channel(id: &str, user: &str, tool: &str, extra_tools: &[&str]) -> Result<HaChannel> {
    let mut grants = vec![tool];
    grants.extend_from_slice(extra_tools);
    let credential = seed_e2e_fixture(id, user, &grants, &[(tool, SLOW_IMAGE, "")])?;
    psql_scalar(&format!(
        "UPDATE tool_manifest SET timeout_seconds = {TOOL_TIMEOUT_SECONDS} WHERE name = '{tool}'"
    ))?;
    Ok(HaChannel {
        id: id.to_string(),
        user: user.to_string(),
        credential_file: write_temp_credential(id, &credential),
    })
}

/// Seeds every channel of `ids` like [`seed_channel`], each for its own user `<user>-<index>` (see there why one user cannot hold
/// several fixture channels). [`clean_channels`] removes the quota buckets of those users with `user`'s.
pub fn seed_channels(ids: &[&str], user: &str, tool: &str) -> Result<Vec<HaChannel>> {
    ids.iter()
        .enumerate()
        .map(|(i, id)| seed_channel(id, &format!("{user}-{i}"), tool, &[]))
        .collect()
}

/// The message that holds a turn inside one call of `tool` for `seconds` (tool-slow sleeps; SIGTERM ends it early).
pub fn hold(tool: &str, seconds: u64) -> String {
    format!(r#"CALL_TOOL:{tool}:{{"seconds":{seconds},"echo":"ha-hold"}}"#)
}

/// A host channel-http adapter whose gRPC session goes to ONE pod (a port-forward to the pod, never the Service). The adapter is
/// declared first so it is killed before its port-forward goes.
pub struct PodAdapter {
    pub adapter: ChannelHttpProcess,
    pub pod: String,
    _pf: PortForward,
}

pub fn adapter_on(pod: &str, channel: &HaChannel) -> Result<PodAdapter> {
    let pf = port_forward_to_pod(pod, 9000)?;
    let adapter = ChannelHttpProcess::start(
        &channel_http_binary()?,
        &format!("http://127.0.0.1:{}", pf.local_port),
        &channel.id,
        &channel.credential_file,
    )?;
    Ok(PodAdapter {
        adapter,
        pod: pod.to_string(),
        _pf: pf,
    })
}

/// One `turn` row, as the HA assertions read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnRow {
    pub id: String,
    pub state: String,
    pub end_reason: String,
    pub owner: String,
    pub admitted_by: String,
    pub resume_count: u32,
}

/// The turn rows of one conversation of `channel`, in queue order.
pub fn turns_in(channel: &str, conv: &str) -> Result<Vec<TurnRow>> {
    let out = psql_scalar(&format!(
        "SELECT id || '|' || state || '|' || coalesce(end_reason, '-') || '|' || owner_instance || '|' || coalesce(admitted_by::text, '-') \
         || '|' || resume_count FROM turn WHERE channel_instance_id = '{channel}' AND conversation_ref = '{conv}' ORDER BY queue_seq"
    ))?;
    out.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let f: Vec<&str> = l.trim().split('|').collect();
            if f.len() != 6 {
                return Err(anyhow!("unexpected turn row {l:?}"));
            }
            Ok(TurnRow {
                id: f[0].to_string(),
                state: f[1].to_string(),
                end_reason: f[2].to_string(),
                owner: f[3].to_string(),
                admitted_by: f[4].to_string(),
                resume_count: f[5]
                    .parse()
                    .with_context(|| format!("resume_count in {l:?}"))?,
            })
        })
        .collect()
}

/// Every turn row of the channels, one line each with its owner's pod, for failure messages (never fails: an error is the text).
pub fn describe_turns(channels: &[&str]) -> String {
    let list = channels.join("','");
    psql_scalar(&format!(
        "SELECT string_agg(t.channel_instance_id || '/' || t.conversation_ref || ' ' || t.id || ' ' || t.state || '/' || coalesce(t.end_reason, '-') \
         || ' owner=' || coalesce(ci.pod_name, t.owner_instance::text) || ' admitted_by=' || coalesce(t.admitted_by::text, '-') \
         || ' resumes=' || t.resume_count || ' execution=' || t.execution, E'\\n' ORDER BY t.queue_seq) \
         FROM turn t LEFT JOIN coordinator_instance ci ON ci.id = t.owner_instance WHERE t.channel_instance_id IN ('{list}')"
    ))
    .unwrap_or_else(|e| format!("(turn rows unreadable: {e:#})"))
}

/// `(assistant rows carrying a tool_use, tool rows)` of a conversation.
pub fn tool_progress(conv: &str) -> Result<(u32, u32)> {
    let n = |sql: String| -> Result<u32> {
        let v = psql_scalar(&sql)?;
        v.trim().parse().with_context(|| format!("count {v:?}"))
    };
    Ok((
        n(format!(
            "SELECT count(*) FROM message m JOIN conversation c ON c.id = m.conversation_id \
             WHERE c.conversation_ref = '{conv}' AND m.role = 'assistant' AND m.content::text LIKE '%tool_use%'"
        ))?,
        n(format!(
            "SELECT count(*) FROM message m JOIN conversation c ON c.id = m.conversation_id \
             WHERE c.conversation_ref = '{conv}' AND m.role = 'tool'"
        ))?,
    ))
}

/// Waits like [`wait_until`], but a probe error (the database or the API server restarting under the test) is "not yet": the
/// last error is part of the timeout message.
pub fn wait_through<T>(
    what: &str,
    budget: Duration,
    interval: Duration,
    mut probe: impl FnMut() -> Result<Option<T>>,
    describe: impl Fn() -> String,
) -> Result<T> {
    let last = std::cell::RefCell::new(String::new());
    wait_until(
        what,
        budget,
        interval,
        || match probe() {
            Ok(v) => Ok(v),
            Err(e) => {
                *last.borrow_mut() = format!("{e:#}");
                Ok(None)
            }
        },
        || format!("{}; last probe error: {}", describe(), last.borrow()),
    )
}

/// Outbox rows of the channels that are not settled: still `pending`, or `failed` / `expired` (a frame that never reached an adapter).
pub fn unsettled_outbox(channels: &[&str]) -> Result<u32> {
    let list = channels.join("','");
    let v = psql_scalar(&format!(
        "SELECT count(*) FROM channel_outbound WHERE channel_instance_id IN ('{list}') AND state IN ('pending', 'failed', 'expired')"
    ))?;
    v.trim()
        .parse()
        .with_context(|| format!("outbox count {v:?}"))
}

/// Removes the channels' turns, outbox rows and conversations and the LLM quota buckets of the users and of their per-channel users
/// (`<user>-<n>`, [`seed_channels`]). A failed statement is reported.
pub fn clean_channels(channels: &[&str], users: &[&str]) {
    let list = channels.join("','");
    let names = users.join("','");
    for sql in [
        format!("DELETE FROM turn WHERE channel_instance_id IN ('{list}')"),
        format!("DELETE FROM channel_outbound WHERE channel_instance_id IN ('{list}')"),
        format!("DELETE FROM conversation WHERE channel_instance_id IN ('{list}')"),
        format!(
            "DELETE FROM quota_bucket WHERE principal IN (SELECT u.id FROM \"user\" u, unnest(ARRAY['{names}']) n \
             WHERE u.username = n OR u.username LIKE n || '-%')"
        ),
    ] {
        if let Err(e) = psql_scalar(&sql) {
            eprintln!("ha cleanup failed ({sql}): {e:#}");
        }
    }
}

/// The names of every foreground Job ever created for `tool` in `turn_id` (`kubeclaw-tool-<tool>-<turn8>-<job8>`): the live Jobs
/// plus the Jobs named by an Event (the job controller's `SuccessfulCreate` outlives a Job the coordinator already deleted).
pub fn tool_jobs_of_turn(tool: &str, turn_id: &str) -> Result<BTreeSet<String>> {
    let prefix = tool_job_prefix(tool, turn_id);
    let mut names: BTreeSet<String> = job_names()?
        .into_iter()
        .filter(|n| n.starts_with(&prefix))
        .collect();
    let events: serde_json::Value = serde_json::from_str(&kubectl(&[
        "-n",
        NAMESPACE,
        "get",
        "events",
        "--field-selector",
        "involvedObject.kind=Job",
        "-o",
        "json",
    ])?)
    .context("parsing kubectl get events")?;
    for ev in events["items"].as_array().into_iter().flatten() {
        if let Some(n) = ev["involvedObject"]["name"]
            .as_str()
            .filter(|n| n.starts_with(&prefix))
        {
            names.insert(n.to_string());
        }
    }
    Ok(names)
}

/// The name prefix of the foreground Jobs of `tool` in `turn_id` (`kubeclaw-tool-<tool>-<turn8>-`).
pub fn tool_job_prefix(tool: &str, turn_id: &str) -> String {
    let turn_part: String = turn_id
        .chars()
        .filter(|c| c.is_alphanumeric())
        .take(8)
        .collect();
    format!("kubeclaw-tool-{tool}-{turn_part}-")
}

/// The live Jobs of `tool` in `turn_id` (a cancelled turn's Job is reaped: this becomes empty).
pub fn live_tool_jobs(tool: &str, turn_id: &str) -> Result<Vec<String>> {
    let prefix = tool_job_prefix(tool, turn_id);
    Ok(job_names()?
        .into_iter()
        .filter(|n| n.starts_with(&prefix))
        .collect())
}

/// The id of the newest `coordinator_instance` row of a pod (live or not): a killed container's row stays without `stopped_at`.
pub fn newest_instance_of_pod(pod: &str) -> Result<String> {
    let v = psql_scalar(&format!(
        "SELECT id FROM coordinator_instance WHERE pod_name = '{pod}' ORDER BY started_at DESC LIMIT 1"
    ))?;
    let v = v.trim().to_string();
    if v.is_empty() {
        return Err(anyhow!("no coordinator_instance row for pod {pod}"));
    }
    Ok(v)
}

/// The pod name of a `coordinator_instance` id.
pub fn pod_of_instance(instance: &str) -> Result<String> {
    Ok(psql_scalar(&format!(
        "SELECT pod_name FROM coordinator_instance WHERE id = '{instance}'"
    ))?
    .trim()
    .to_string())
}

/// `GET /readyz` on a pod's blob port (9001) through an already-open port-forward: `(status, body)`.
pub fn readyz(local_port: u16) -> Result<(u16, String)> {
    let resp = reqwest::blocking::Client::new()
        .get(format!("http://127.0.0.1:{local_port}/readyz"))
        .timeout(Duration::from_secs(5))
        .send()
        .context("GET /readyz")?;
    let status = resp.status().as_u16();
    Ok((status, resp.text().unwrap_or_default().trim().to_string()))
}

/// The unsolicited Ends an adapter received for `turn_id`.
pub fn ends_for(adapter: &ChannelHttpProcess, turn_id: &str) -> Result<Vec<serde_json::Value>> {
    Ok(adapter
        .unsolicited()?
        .into_iter()
        .filter(|e| e["turn_id"] == turn_id)
        .collect())
}

/// The coordinator instance of every `channel_session` row of `channel`, oldest attach first.
pub fn session_instances(channel: &str) -> Result<Vec<String>> {
    Ok(psql_scalar(&format!(
        "SELECT instance FROM channel_session WHERE channel_instance_id = '{channel}' ORDER BY attach_seq"
    ))?
    .lines()
    .map(|l| l.trim().to_string())
    .filter(|l| !l.is_empty())
    .collect())
}

/// Waits until `channel` has exactly the sessions of `instances` (in attach order): an adapter attached or a killed one's row gone.
pub fn wait_sessions<S: AsRef<str>>(channel: &str, instances: &[S]) -> Result<()> {
    let want: Vec<String> = instances.iter().map(|s| s.as_ref().to_string()).collect();
    wait_until(
        &format!("the sessions of {channel} being {want:?}"),
        Duration::from_secs(60),
        Duration::from_millis(250),
        || Ok((session_instances(channel)? == want).then_some(())),
        || format!("{:?}", session_instances(channel)),
    )
}

/// The bootstrap admin the HA suite uses for `kubeclaw-admin` operations (passwords, users, grants).
pub const HA_ADMIN: &str = "ha-suite-admin";
pub const HA_ADMIN_PW: &str = "ha-suite-admin-password-1";

/// Runs `kubeclaw-admin <args> --token <admin token>` and returns stdout; a failure names stderr.
pub fn admin_op(admin: &AdminSession, args: &[&str], stdin: Option<&str>) -> Result<String> {
    let mut full = args.to_vec();
    full.extend(["--token", &admin.token]);
    let (ok, out, err) = run_admin_cli(&admin.binary, &admin.addr, &full, stdin)?;
    if !ok {
        return Err(anyhow!("kubeclaw-admin {args:?} failed: {err}"));
    }
    Ok(out)
}

/// Gives an existing user (a fixture principal) a local password.
pub fn set_local_password(admin: &AdminSession, user: &str, password: &str) -> Result<()> {
    admin_op(
        admin,
        &["user", "set-password", "--username", user],
        Some(&format!("{password}\n")),
    )
    .map(|_| ())
}

/// `POST /v1/session` through `base` (a port-forward to one pod's admin listener, 9002), waiting out the login throttle (429, shared
/// by every file on a cluster); any other failure is returned at once.
pub fn login_local(base: &str, user: &str, password: &str) -> Result<String> {
    let last = std::cell::RefCell::new(String::new());
    wait_until(
        &format!("a login as {user} through {base} past the throttle"),
        Duration::from_secs(90),
        Duration::from_secs(3),
        || {
            let resp = reqwest::blocking::Client::new()
                .post(format!("{base}/v1/session"))
                .json(&serde_json::json!({"type": "local", "username": user, "password": password}))
                .timeout(Duration::from_secs(30))
                .send()
                .context("POST /v1/session")?;
            let status = resp.status().as_u16();
            let body = resp.text().unwrap_or_default();
            match status {
                200 | 201 => {
                    let v: serde_json::Value = serde_json::from_str(&body)
                        .with_context(|| format!("login body was not JSON: {body}"))?;
                    v["token"]
                        .as_str()
                        .map(|t| Some(t.to_string()))
                        .ok_or_else(|| anyhow!("login answered {status} without a token: {body}"))
                }
                429 => {
                    *last.borrow_mut() = body;
                    Ok(None)
                }
                _ => Err(anyhow!(
                    "login as {user} through {base} answered {status}: {body}"
                )),
            }
        },
        || format!("still throttled (429): {}", last.borrow()),
    )
}

/// `GET <base><path>` with a bearer token: `(status, JSON body or null)`.
pub fn api_get(base: &str, token: &str, path: &str) -> Result<(u16, serde_json::Value)> {
    let resp = reqwest::blocking::Client::new()
        .get(format!("{base}{path}"))
        .bearer_auth(token)
        .timeout(Duration::from_secs(30))
        .send()
        .with_context(|| format!("GET {base}{path}"))?;
    let status = resp.status().as_u16();
    Ok((status, resp.json().unwrap_or(serde_json::Value::Null)))
}

/// One frame of an [`IdSse`] stream.
#[derive(Debug, Clone)]
pub struct IdFrame {
    /// The `id:` line, absent on control frames (`reset`, `session_expired`).
    pub id: Option<String>,
    pub name: String,
    pub data: serde_json::Value,
}

/// A long-lived SSE response read on a background thread, like `SseCollector`, that also keeps each frame's `id:` (a resume test
/// sends it back as `Last-Event-ID`). The thread ends when the server closes the stream or the connection breaks.
pub struct IdSse {
    frames: std::sync::Arc<std::sync::Mutex<Vec<IdFrame>>>,
    status: std::sync::Arc<std::sync::Mutex<Option<u16>>>,
    closed: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl IdSse {
    pub fn start(request: reqwest::blocking::RequestBuilder) -> IdSse {
        use std::io::BufRead;
        let frames = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let status = std::sync::Arc::new(std::sync::Mutex::new(None));
        let closed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (fr, st, cl) = (frames.clone(), status.clone(), closed.clone());
        std::thread::spawn(move || {
            if let Ok(resp) = request.send() {
                *st.lock().unwrap() = Some(resp.status().as_u16());
                let (mut id, mut name, mut data) = (None, String::new(), String::new());
                for line in std::io::BufReader::new(resp).lines() {
                    let Ok(line) = line else { break };
                    if let Some(v) = line.strip_prefix("id:") {
                        id = Some(v.trim().to_string());
                    } else if let Some(v) = line.strip_prefix("event:") {
                        name = v.trim().to_string();
                    } else if let Some(v) = line.strip_prefix("data:") {
                        if !data.is_empty() {
                            data.push('\n');
                        }
                        data.push_str(v.strip_prefix(' ').unwrap_or(v));
                    } else if line.is_empty() && !data.is_empty() {
                        let value = serde_json::from_str(&data)
                            .unwrap_or(serde_json::Value::String(data.clone()));
                        fr.lock().unwrap().push(IdFrame {
                            id: id.take(),
                            name: std::mem::take(&mut name),
                            data: value,
                        });
                        data.clear();
                    }
                }
            }
            cl.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        IdSse {
            frames,
            status,
            closed,
        }
    }

    pub fn frames(&self) -> Vec<IdFrame> {
        self.frames.lock().unwrap().clone()
    }

    pub fn status(&self) -> Option<u16> {
        *self.status.lock().unwrap()
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Waits for the first frame named `name` whose data `matches`; returns it.
    pub fn wait_frame(
        &self,
        name: &str,
        budget: Duration,
        matches: impl Fn(&serde_json::Value) -> bool,
    ) -> Result<IdFrame> {
        wait_until(
            &format!("an SSE frame {name:?}"),
            budget,
            Duration::from_millis(200),
            || {
                Ok(self
                    .frames()
                    .into_iter()
                    .find(|f| f.name == name && matches(&f.data)))
            },
            || {
                format!(
                    "{:?} (closed: {}, status: {:?})",
                    self.frames(),
                    self.is_closed(),
                    self.status()
                )
            },
        )
    }
}

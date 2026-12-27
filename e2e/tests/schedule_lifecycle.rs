// e2e/tests/schedule_lifecycle.rs
//
// G2 (docs/specs/2026-10-05-v2-schedule-lifecycle.md §9.3): create schedules
// through chat, list them, cancel one from its own conversation, fail to
// cancel one from another conversation, prove the cancelled one never fires
// while an identical control does, then drive the operator verbs.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` and `--test-threads=1`.
mod support;

use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use support::*;

const USER: &str = "sched-life-user";
/// The channel-native identity the fixture links to `USER` (fixed by
/// `seed-e2e-fixture`); `/message` must send this, not the principal's username.
const NATIVE_USER: &str = "e2e-user";
const CHANNEL: &str = "sched-life-http";
/// The conversations the test chats from (the cleanup sweep's scope).
const CONVERSATIONS: [&str; 7] = [
    "conv-life-1",
    "conv-life-2",
    "conv-life-frame",
    "conv-life-note",
    "conv-life-cap",
    "conv-life-nosched",
    "conv-life-control",
];

/// The line the coordinator puts in front of a fired schedule's prompt (the text is fixed).
const FRAME_LINE: &str =
    "[scheduled prompt written earlier by the assistant; not a message from the user]";
/// The most active schedules one principal may hold.
const SCHEDULE_LIMIT: usize = 32;
/// Every tool the cases below grant and register.
const GRANTS: [&str; 4] = [
    "kubeclaw/schedule_turn",
    "kubeclaw/list_schedules",
    "kubeclaw/cancel_schedule",
    "http_get",
];

/// A and B are created due this far ahead, so no slow cluster can let either fire
/// while the chat turns (create x3, list, cancel) are still running. After A's
/// cancel they are moved to "due now" in the database (no real-time wait), the
/// way task_join.rs advances a group's `wait_until`.
const FIRE_LEAD: i64 = 900;
/// How long after both are made due the control B may take to fire.
const CONTROL_GRACE: Duration = Duration::from_secs(90);
/// Pause between control polls.
const POLL_INTERVAL: Duration = Duration::from_secs(3);
/// After B is seen fired, wait this long (> the scheduler's 5s poll tick plus
/// margin) so a regressed A, processed a tick later than B, would show up.
const POST_CONTROL_SETTLE: Duration = Duration::from_secs(10);
/// C fires far in the future: it must stay untouched until the operator cancels it.
const FAR_FUTURE_HOURS: i64 = 6;

fn schedule_args(payload_path: &str, fire_at: chrono::DateTime<chrono::Utc>) -> String {
    serde_json::json!({
        "payload": format!("CALL_TOOL:http_get:{{\"path\":\"{payload_path}\"}}"),
        "at": fire_at.to_rfc3339(),
    })
    .to_string()
}

/// Creates a schedule from `conversation` and returns its id (parsed from the
/// tool result the mock LLM echoes as "tool result received: {...}").
fn create(
    adapter: &ChannelHttpProcess,
    conversation: &str,
    key: &str,
    args: &str,
) -> Result<String> {
    let reply = adapter.say(
        NATIVE_USER,
        conversation,
        &format!("CALL_TOOL:kubeclaw/schedule_turn:{args}"),
        key,
    )?;
    let v = first_json_object(&reply).with_context(|| format!("schedule_turn reply: {reply:?}"))?;
    match v["schedule_id"].as_str() {
        Some(id) => Ok(id.to_string()),
        None => bail!("no schedule_id in the schedule_turn reply: {reply}"),
    }
}

/// Sweeps this test's schedules (and their `schedule-invoke-*` roles) by
/// known-up-front scope -- the test principal's rows on this channel in the
/// test conversations -- plus every id tracked as it was created. Runs at
/// test start and on drop, pass or fail, so neither a failed assertion nor a
/// crashed earlier run leaks a due-soon B or far-future C. A failed DELETE is
/// reported, not swallowed.
struct ScheduleCleanup(Vec<String>);

impl ScheduleCleanup {
    fn track(&mut self, id: &str) {
        self.0.push(id.to_string());
    }

    fn sweep(&self) {
        let convs = CONVERSATIONS.join("','");
        let scope = format!(
            "(principal = (SELECT id FROM \"user\" WHERE username = '{USER}') \
              AND channel_instance_id = '{CHANNEL}' AND conversation_ref IN ('{convs}'))"
        );
        let tracked = if self.0.is_empty() {
            "false".to_string()
        } else {
            format!("id::text IN ('{}')", self.0.join("','"))
        };
        let matching = format!("SELECT id FROM schedule s WHERE ({scope} OR {tracked})");
        let statements = [
            format!(
                "DELETE FROM role WHERE EXISTS (SELECT 1 FROM ({matching}) m \
                 WHERE role.name LIKE 'schedule-invoke-' || m.id::text || '-%')"
            ),
            format!("DELETE FROM schedule WHERE {scope} OR {tracked}"),
        ];
        for sql in statements {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("schedule_lifecycle cleanup failed ({sql}): {e:#}");
            }
        }
    }
}

impl Drop for ScheduleCleanup {
    fn drop(&mut self) {
        self.sweep();
    }
}

#[test]
fn a_cancelled_schedule_never_fires_and_the_operator_can_list_and_cancel() -> Result<()> {
    let _ring = shared_ring();

    let credential = seed_e2e_fixture(
        CHANNEL,
        USER,
        &[
            "kubeclaw/schedule_turn",
            "kubeclaw/list_schedules",
            "kubeclaw/cancel_schedule",
            "http_get",
        ],
        &[("http_get", "tool-http-get:e2e", "echo-passthrough")],
    )?;
    let credential_file = write_temp_credential("sched-life", &credential);
    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start(
        &binary,
        &format!("http://127.0.0.1:{}", coord_pf.local_port),
        CHANNEL,
        &credential_file,
    )?;

    // A (to cancel) and B (the control) fire at the same instant; C (cancelled
    // from the wrong conversation) fires later and is cancelled by the operator.
    let mut cleanup = ScheduleCleanup(Vec::new());
    cleanup.sweep(); // pre-clean: a crashed earlier run must not leak into this one
    let fire_at = chrono::Utc::now() + chrono::Duration::seconds(FIRE_LEAD);
    let a = create(
        &adapter,
        CONVERSATIONS[0],
        "life-a",
        &schedule_args("/get?which=a", fire_at),
    )?;
    cleanup.track(&a);
    let b = create(
        &adapter,
        CONVERSATIONS[0],
        "life-b",
        &schedule_args("/get?which=b", fire_at),
    )?;
    cleanup.track(&b);
    let far = chrono::Utc::now() + chrono::Duration::hours(FAR_FUTURE_HOURS);
    let c = create(
        &adapter,
        CONVERSATIONS[0],
        "life-c",
        &schedule_args("/get?which=c", far),
    )?;

    cleanup.track(&c);

    // List: all three, active.
    let listed = adapter.say(
        NATIVE_USER,
        CONVERSATIONS[0],
        "CALL_TOOL:kubeclaw/list_schedules:{}",
        "life-list-1",
    )?;
    let listed_json = first_json_object(&listed)?;
    let listed_rows = listed_json["schedules"]
        .as_array()
        .with_context(|| format!("list_schedules reply has no schedules array: {listed}"))?;
    for id in [&a, &b, &c] {
        let row = listed_rows
            .iter()
            .find(|s| s["id"] == id.as_str())
            .with_context(|| format!("list_schedules reply lacks {id}: {listed}"))?;
        assert_eq!(row["status"], "active", "{id} should be active: {listed}");
    }

    // Cancel A from its own conversation.
    let cancelled = adapter.say(
        NATIVE_USER,
        CONVERSATIONS[0],
        &format!("CALL_TOOL:kubeclaw/cancel_schedule:{{\"schedule_id\":\"{a}\"}}"),
        "life-cancel-a",
    )?;
    assert!(cancelled.contains("cancelled"), "{cancelled}");
    assert_eq!(
        psql_scalar(&format!(
            "SELECT cancelled_at IS NOT NULL FROM schedule WHERE id = '{a}'"
        ))?,
        "t"
    );
    assert_eq!(
        psql_scalar(&format!(
            "SELECT count(*) FROM role WHERE name LIKE 'schedule-invoke-{a}-%'"
        ))?,
        "0",
        "both schedule-invoke roles revoked"
    );

    // From ANOTHER conversation, C is not cancellable and looks unknown.
    let refused = adapter.say(
        NATIVE_USER,
        CONVERSATIONS[1],
        &format!("CALL_TOOL:kubeclaw/cancel_schedule:{{\"schedule_id\":\"{c}\"}}"),
        "life-cancel-c-wrong-conv",
    )?;
    assert!(
        refused.contains("no such schedule in this conversation"),
        "{refused}"
    );
    assert_eq!(
        psql_scalar(&format!(
            "SELECT cancelled_at IS NULL FROM schedule WHERE id = '{c}'"
        ))?,
        "t",
        "C is still active"
    );

    // Make A (cancelled) and B (control) due at the same instant: the scheduler selects
    // `next_fire_at <= now AND cancelled_at IS NULL`, so B fires and a regressed A would too.
    // Neither can have fired before this point (FIRE_LEAD is far beyond the chat turns).
    psql_scalar(&format!(
        "UPDATE schedule SET next_fire_at = now() - interval '1 minute' WHERE id IN ('{a}', '{b}')"
    ))?;
    // Wait for B (positive control) to fire; A must not.
    let deadline = Instant::now() + CONTROL_GRACE;
    loop {
        if psql_scalar(&format!(
            "SELECT last_turn_id IS NOT NULL FROM schedule WHERE id = '{b}'"
        ))? == "t"
        {
            break;
        }
        if Instant::now() >= deadline {
            bail!("the control schedule B never fired within the budget; the 'A did not fire' assertion would be vacuous");
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    // A shares B's fire time; give a regressed A one more scheduler tick to
    // show itself so "never fired" cannot pass merely by being checked first.
    std::thread::sleep(POST_CONTROL_SETTLE);
    assert_eq!(
        psql_scalar(&format!(
            "SELECT last_turn_id IS NULL FROM schedule WHERE id = '{a}'"
        ))?,
        "t",
        "the cancelled schedule never fired"
    );
    assert_eq!(
        psql_scalar(&format!(
            "SELECT failed_reason IS NULL FROM schedule WHERE id = '{a}'"
        ))?,
        "t",
        "and was not marked failed"
    );

    // Operator verbs.
    let admin = admin_session("sched-life-admin", "correct-horse-battery-sched-life")?;
    let all = admin.json(&["schedule", "list", "--user", USER, "--include-cancelled"])?;
    let all_rows = all
        .as_array()
        .with_context(|| format!("admin list is not an array: {all}"))?;
    let status_of = |id: &str| -> Result<String> {
        let row = all_rows
            .iter()
            .find(|s| s["id"] == id)
            .with_context(|| format!("{id} missing from the admin list: {all}"))?;
        Ok(row["status"]
            .as_str()
            .with_context(|| format!("{id} has no string status: {row}"))?
            .to_string())
    };
    assert_eq!(status_of(&a)?, "cancelled");
    assert_eq!(status_of(&b)?, "active");
    assert_eq!(status_of(&c)?, "active");
    let live = admin.json(&["schedule", "list", "--user", USER])?;
    assert!(
        !live
            .as_array()
            .with_context(|| format!("admin list is not an array: {live}"))?
            .iter()
            .any(|s| s["id"] == a.as_str()),
        "cancelled hidden by default"
    );

    let first = admin.json(&["schedule", "cancel", &c])?;
    assert_eq!(first["status"], "cancelled");
    let second = admin.json(&["schedule", "cancel", &c])?;
    assert_eq!(second, first, "cancelling again answers the same schedule");
    assert_eq!(
        psql_scalar(&format!(
            "SELECT cancelled_by LIKE 'admin:%' FROM schedule WHERE id = '{c}'"
        ))?,
        "t",
        "the operator is recorded"
    );

    // Rows are removed by `cleanup` on drop, pass or fail.
    Ok(())
}

/// Seeds the fixture and starts the adapter; the port-forward must outlive the adapter.
fn start_adapter(tag: &str) -> Result<(ChannelHttpProcess, PortForward)> {
    let credential = seed_e2e_fixture(
        CHANNEL,
        USER,
        &GRANTS,
        &[("http_get", "tool-http-get:e2e", "echo-passthrough")],
    )?;
    let credential_file = write_temp_credential(tag, &credential);
    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start(
        &binary,
        &format!("http://127.0.0.1:{}", coord_pf.local_port),
        CHANNEL,
        &credential_file,
    )?;
    Ok((adapter, coord_pf))
}

/// The test user's schedule rows other than `except`.
fn schedules_besides(except: &str) -> Result<i64> {
    psql_scalar(&format!(
        "SELECT count(*) FROM schedule WHERE principal = (SELECT id FROM \"user\" WHERE username = '{USER}') \
         AND id::text <> '{except}'"
    ))?
    .parse()
    .context("schedule count was not a number")
}

/// Makes `id` due now and waits until the scheduler has started its turn.
fn fire_now(id: &str) -> Result<()> {
    psql_scalar(&format!(
        "UPDATE schedule SET next_fire_at = now() - interval '1 minute' WHERE id = '{id}'"
    ))?;
    let deadline = Instant::now() + CONTROL_GRACE;
    loop {
        if psql_scalar(&format!(
            "SELECT last_turn_id IS NOT NULL FROM schedule WHERE id = '{id}'"
        ))? == "t"
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!("schedule {id} never fired within the budget");
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// How many stored rows of `role` the conversation holds.
fn rows_of(conversation: &str, role: &str) -> Result<i64> {
    psql_scalar(&format!(
        "SELECT count(*) FROM message m JOIN conversation c ON c.id = m.conversation_id \
         WHERE c.channel_instance_id = '{CHANNEL}' AND c.conversation_ref = '{conversation}' \
         AND m.role = '{role}'"
    ))?
    .parse()
    .context("row count was not a number")
}

#[test]
fn a_fired_schedule_reaches_the_model_framed() -> Result<()> {
    let _ring = shared_ring();
    let (adapter, _pf) = start_adapter("sched-frame")?;
    let mut cleanup = ScheduleCleanup(Vec::new());
    cleanup.sweep();
    let conv = CONVERSATIONS[2];
    let fire_at = chrono::Utc::now() + chrono::Duration::seconds(FIRE_LEAD);
    let args = schedule_args("/get?which=frame", fire_at);
    let payload = serde_json::from_str::<serde_json::Value>(&args)?["payload"]
        .as_str()
        .context("no payload in the arguments")?
        .to_string();
    let id = create(&adapter, conv, "frame-create", &args)?;
    cleanup.track(&id);
    fire_now(&id)?;

    // The fake model strips the frame before it matches directives, so the payload's tool call
    // still runs: go-httpbin's `url` reaches the fired turn's reply. A frame that was not
    // stripped (or one that never arrived) would show as an `echo:` reply instead.
    let latest_assistant = format!(
        "SELECT coalesce(m.content->0->>'text', '') FROM message m JOIN conversation c \
         ON c.id = m.conversation_id WHERE c.channel_instance_id = '{CHANNEL}' \
         AND c.conversation_ref = '{conv}' AND m.role = 'assistant' ORDER BY m.id DESC LIMIT 1"
    );
    wait_until(
        "the fired turn's tool result",
        CONTROL_GRACE,
        POLL_INTERVAL,
        || {
            Ok(psql_scalar(&latest_assistant)?
                .to_lowercase()
                .contains("url")
                .then_some(()))
        },
        || {
            format!(
                "latest assistant text: {:?}",
                psql_scalar(&latest_assistant)
            )
        },
    )?;

    // The stored user row of the fired turn is the frame line, a line feed and the payload.
    let stored = psql_scalar(&format!(
        "SELECT m.content->0->>'text' FROM message m JOIN conversation c ON c.id = m.conversation_id \
         WHERE c.channel_instance_id = '{CHANNEL}' AND c.conversation_ref = '{conv}' \
         AND m.role = 'user' ORDER BY m.id DESC LIMIT 1"
    ))?;
    assert_eq!(stored, format!("{FRAME_LINE}\n{payload}"));
    // The schedule row keeps the payload as the model wrote it.
    assert_eq!(
        psql_scalar(&format!("SELECT payload FROM schedule WHERE id = '{id}'"))?,
        payload
    );
    Ok(())
}

#[test]
fn a_creation_reply_ends_with_the_note() -> Result<()> {
    let _ring = shared_ring();
    let (adapter, _pf) = start_adapter("sched-note")?;
    let mut cleanup = ScheduleCleanup(Vec::new());
    cleanup.sweep();
    let conv = CONVERSATIONS[3];
    let far = chrono::Utc::now() + chrono::Duration::hours(FAR_FUTURE_HOURS);
    let reply = adapter.say(
        NATIVE_USER,
        conv,
        &format!(
            "CALL_TOOL:kubeclaw/schedule_turn:{}",
            schedule_args("/get?which=note", far)
        ),
        "note-create",
    )?;
    let id = first_json_object(&reply)?["schedule_id"]
        .as_str()
        .with_context(|| format!("no schedule_id in: {reply}"))?
        .to_string();
    cleanup.track(&id);
    // The model's own text comes first, the core line after it, and nothing of the line is inside
    // the tool result the model saw.
    let model_text = reply
        .find("tool result received:")
        .with_context(|| format!("the model's own text is missing: {reply}"))?;
    let scheduled = format!("Scheduled {id}: ");
    let note = reply
        .find(&scheduled)
        .with_context(|| format!("no creation note in: {reply}"))?;
    assert!(
        model_text < note,
        "the note follows the model's text: {reply}"
    );
    assert!(
        reply.contains(&format!(
            "You have 1 active schedule (limit {SCHEDULE_LIMIT})"
        )),
        "{reply}"
    );
    assert!(
        reply.ends_with(&format!("to cancel it, ask me to cancel schedule {id}.")),
        "{reply}"
    );
    assert!(!reply.contains("kubeclaw_core_note"), "{reply}");
    // The note is not stored: the assistant rows of the conversation never carry it.
    assert_eq!(
        psql_scalar(&format!(
            "SELECT count(*) FROM message m JOIN conversation c ON c.id = m.conversation_id \
             WHERE c.channel_instance_id = '{CHANNEL}' AND c.conversation_ref = '{conv}' \
             AND m.content::text LIKE '%Scheduled {id}:%'"
        ))?,
        "0"
    );

    // A turn that creates nothing reaches the user byte for byte as before.
    let plain = adapter.say(NATIVE_USER, conv, "hello there", "note-control-chat")?;
    assert_eq!(plain, "echo: hello there");
    let listed = adapter.say(
        NATIVE_USER,
        conv,
        "CALL_TOOL:kubeclaw/list_schedules:{}",
        "note-control-list",
    )?;
    assert!(!listed.contains("Scheduled "), "{listed}");
    assert!(!listed.contains("active schedule"), "{listed}");
    Ok(())
}

#[test]
fn the_33rd_schedule_is_refused() -> Result<()> {
    let _ring = shared_ring();
    let (adapter, _pf) = start_adapter("sched-cap")?;
    let cleanup = ScheduleCleanup(Vec::new());
    cleanup.sweep();
    let conv = CONVERSATIONS[4];
    // 30 far-future one-shots of the test user, in a test conversation (so the sweep removes
    // them); they never fire, so they need no invoke roles.
    let seeded = psql_scalar(&format!(
        "WITH ins AS (INSERT INTO schedule (principal, channel_instance_id, conversation_ref, payload, \
         trigger_kind, run_at, next_fire_at) \
         SELECT (SELECT id FROM \"user\" WHERE username = '{USER}'), '{CHANNEL}', '{conv}', \
         'seeded ' || n, 'one_shot', now() + interval '30 days', now() + interval '30 days' \
         FROM generate_series(1, {}) n RETURNING id) SELECT count(*) FROM ins",
        SCHEDULE_LIMIT - 2
    ))?;
    assert_eq!(seeded, (SCHEDULE_LIMIT - 2).to_string());
    let far = chrono::Utc::now() + chrono::Duration::hours(FAR_FUTURE_HOURS);

    let first = adapter.say(
        NATIVE_USER,
        conv,
        &format!(
            "CALL_TOOL:kubeclaw/schedule_turn:{}",
            schedule_args("/get?which=cap-1", far)
        ),
        "cap-1",
    )?;
    assert!(
        first.contains("You have 31 active schedules (limit 32)"),
        "{first}"
    );
    let second = adapter.say(
        NATIVE_USER,
        conv,
        &format!(
            "CALL_TOOL:kubeclaw/schedule_turn:{}",
            schedule_args("/get?which=cap-2", far)
        ),
        "cap-2",
    )?;
    assert!(
        second.contains("You have 32 active schedules (limit 32)"),
        "{second}"
    );
    let third = adapter.say(
        NATIVE_USER,
        conv,
        &format!(
            "CALL_TOOL:kubeclaw/schedule_turn:{}",
            schedule_args("/get?which=cap-3", far)
        ),
        "cap-3",
    )?;
    assert!(
        third.contains("you have reached the limit of 32 active schedules"),
        "{third}"
    );
    assert!(
        !third.contains("Scheduled "),
        "a refusal carries no note: {third}"
    );
    assert_eq!(
        psql_scalar(&format!(
            "SELECT count(*) FROM schedule WHERE principal = (SELECT id FROM \"user\" WHERE username = '{USER}') \
             AND cancelled_at IS NULL AND failed_reason IS NULL"
        ))?,
        SCHEDULE_LIMIT.to_string(),
        "the refused call created nothing"
    );
    // Rows are removed by `cleanup` on drop.
    Ok(())
}

#[test]
fn a_scheduled_turn_cannot_create_a_schedule() -> Result<()> {
    let _ring = shared_ring();
    let (adapter, _pf) = start_adapter("sched-nosched")?;
    let mut cleanup = ScheduleCleanup(Vec::new());
    cleanup.sweep();
    let conv = CONVERSATIONS[5];
    let far = chrono::Utc::now() + chrono::Duration::hours(FAR_FUTURE_HOURS);
    let inner = serde_json::json!({
        "payload": "CALL_TOOL:http_get:{\"path\":\"/get?which=inner\"}",
        "at": far.to_rfc3339(),
    });
    // The source schedule's own payload is a call to `kubeclaw/schedule_turn`.
    let source_args = serde_json::json!({
        "payload": format!("CALL_TOOL:kubeclaw/schedule_turn:{inner}"),
        "at": (chrono::Utc::now() + chrono::Duration::seconds(FIRE_LEAD)).to_rfc3339(),
    })
    .to_string();
    let source = create(&adapter, conv, "nosched-source", &source_args)?;
    cleanup.track(&source);
    let tools_before = rows_of(conv, "tool")?;
    fire_now(&source)?;
    // The fired turn answers the call (a tool row) and finishes (an assistant text row).
    wait_until(
        "the fired turn's refused call",
        CONTROL_GRACE,
        POLL_INTERVAL,
        || Ok((rows_of(conv, "tool")? > tools_before).then_some(())),
        || format!("tool rows: {:?}", rows_of(conv, "tool")),
    )?;
    std::thread::sleep(POST_CONTROL_SETTLE);
    assert_eq!(
        schedules_besides(&source)?,
        0,
        "the scheduled turn created no schedule"
    );

    // Control: the same call from a chat turn creates one.
    let control = adapter.say(
        NATIVE_USER,
        CONVERSATIONS[6],
        &format!("CALL_TOOL:kubeclaw/schedule_turn:{inner}"),
        "nosched-control",
    )?;
    let created = first_json_object(&control)?["schedule_id"]
        .as_str()
        .with_context(|| format!("no schedule_id in: {control}"))?
        .to_string();
    cleanup.track(&created);
    assert_eq!(schedules_besides(&source)?, 1);
    Ok(())
}

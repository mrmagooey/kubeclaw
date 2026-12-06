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
const CONVERSATIONS: [&str; 2] = ["conv-life-1", "conv-life-2"];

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

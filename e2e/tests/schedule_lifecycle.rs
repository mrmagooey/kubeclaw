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

use anyhow::{bail, Result};
use support::*;

const USER: &str = "sched-life-user";
const CHANNEL: &str = "sched-life-http";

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
        USER,
        conversation,
        &format!("CALL_TOOL:kubeclaw/schedule_turn:{args}"),
        key,
    )?;
    let v = first_json_object(&reply)?;
    match v["schedule_id"].as_str() {
        Some(id) => Ok(id.to_string()),
        None => bail!("no schedule_id in the schedule_turn reply: {reply}"),
    }
}

fn db(sql: &str) -> Result<String> {
    psql_scalar(sql)
}

/// Deletes every schedule the test created, on success or on a failing
/// assertion, so a leaked due-soon B or far-future C never reaches later runs.
struct ScheduleCleanup(Vec<String>);

impl Drop for ScheduleCleanup {
    fn drop(&mut self) {
        if self.0.is_empty() {
            return;
        }
        let ids = self.0.join("','");
        let _ = db(&format!("DELETE FROM schedule WHERE id IN ('{ids}')"));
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
    let fire_at = chrono::Utc::now() + chrono::Duration::seconds(120);
    let a = create(
        &adapter,
        "conv-life-1",
        "life-a",
        &schedule_args("/get?which=a", fire_at),
    )?;
    cleanup.0.push(a.clone());
    let b = create(
        &adapter,
        "conv-life-1",
        "life-b",
        &schedule_args("/get?which=b", fire_at),
    )?;
    cleanup.0.push(b.clone());
    let far = chrono::Utc::now() + chrono::Duration::hours(6);
    let c = create(
        &adapter,
        "conv-life-1",
        "life-c",
        &schedule_args("/get?which=c", far),
    )?;

    cleanup.0.push(c.clone());

    // List: all three, active.
    let listed = adapter.say(
        USER,
        "conv-life-1",
        "CALL_TOOL:kubeclaw/list_schedules:{}",
        "life-list-1",
    )?;
    let listed_json = first_json_object(&listed)?;
    let listed_rows = listed_json["schedules"]
        .as_array()
        .unwrap_or_else(|| panic!("list_schedules reply has no schedules array: {listed}"));
    for id in [&a, &b, &c] {
        let row = listed_rows
            .iter()
            .find(|s| s["id"] == id.as_str())
            .unwrap_or_else(|| panic!("list_schedules reply lacks {id}: {listed}"));
        assert_eq!(row["status"], "active", "{id} should be active: {listed}");
    }

    // Cancel A from its own conversation.
    let cancelled = adapter.say(
        USER,
        "conv-life-1",
        &format!("CALL_TOOL:kubeclaw/cancel_schedule:{{\"schedule_id\":\"{a}\"}}"),
        "life-cancel-a",
    )?;
    if chrono::Utc::now() >= fire_at - chrono::Duration::seconds(20) {
        bail!("cluster too slow: A may have fired before its cancel landed (cancel returned with under 20s to spare)");
    }
    assert!(cancelled.contains("cancelled"), "{cancelled}");
    assert_eq!(
        db(&format!(
            "SELECT cancelled_at IS NOT NULL FROM schedule WHERE id = '{a}'"
        ))?,
        "t"
    );
    assert_eq!(
        db(&format!(
            "SELECT count(*) FROM role WHERE name LIKE 'schedule-invoke-{a}-%'"
        ))?,
        "0",
        "both schedule-invoke roles revoked"
    );

    // From ANOTHER conversation, C is not cancellable and looks unknown.
    let refused = adapter.say(
        USER,
        "conv-life-2",
        &format!("CALL_TOOL:kubeclaw/cancel_schedule:{{\"schedule_id\":\"{c}\"}}"),
        "life-cancel-c-wrong-conv",
    )?;
    assert!(
        refused.contains("no such schedule in this conversation"),
        "{refused}"
    );
    assert_eq!(
        db(&format!(
            "SELECT cancelled_at IS NULL FROM schedule WHERE id = '{c}'"
        ))?,
        "t",
        "C is still active"
    );

    // Wait past the fire time: B (positive control) fires, A does not.
    let deadline = Instant::now()
        + (fire_at - chrono::Utc::now()).to_std().unwrap_or_default()
        + Duration::from_secs(90);
    loop {
        if db(&format!(
            "SELECT last_turn_id IS NOT NULL FROM schedule WHERE id = '{b}'"
        ))? == "t"
        {
            break;
        }
        if Instant::now() >= deadline {
            bail!("the control schedule B never fired within the budget; the 'A did not fire' assertion would be vacuous");
        }
        std::thread::sleep(Duration::from_secs(3));
    }
    assert_eq!(
        db(&format!(
            "SELECT last_turn_id IS NULL FROM schedule WHERE id = '{a}'"
        ))?,
        "t",
        "the cancelled schedule never fired"
    );
    assert_eq!(
        db(&format!(
            "SELECT failed_reason IS NULL FROM schedule WHERE id = '{a}'"
        ))?,
        "t",
        "and was not marked failed"
    );

    // Operator verbs.
    let admin = admin_session("sched-life-admin", "correct-horse-battery-sched-life")?;
    let all = admin.json(&[
        "schedule",
        "list",
        "--principal",
        USER,
        "--include-cancelled",
    ])?;
    let status_of = |id: &str| -> String {
        all["schedules"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["id"] == id)
            .unwrap_or_else(|| panic!("{id} missing from the admin list: {all}"))["status"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_eq!(status_of(&a), "cancelled");
    assert_eq!(status_of(&b), "active");
    assert_eq!(status_of(&c), "active");
    let live = admin.json(&["schedule", "list", "--principal", USER])?;
    assert!(
        !live["schedules"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["id"] == a.as_str()),
        "cancelled hidden by default"
    );

    let first = admin.json(&["schedule", "cancel", &c])?;
    assert_eq!(first["already_cancelled"], false);
    let second = admin.json(&["schedule", "cancel", &c])?;
    assert_eq!(second["already_cancelled"], true);
    assert_eq!(
        db(&format!(
            "SELECT cancelled_by LIKE 'admin:%' FROM schedule WHERE id = '{c}'"
        ))?,
        "t",
        "the operator is recorded"
    );

    // Rows are removed by `cleanup` on drop, pass or fail.
    Ok(())
}

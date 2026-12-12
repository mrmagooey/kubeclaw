// e2e/tests/replica_singletons.rs
//
// Coordinator HA R4 (docs/specs/2026-12-11-v2-coordinator-ha.md): with TWO active coordinator replicas, a due schedule fires ONCE (the
// scheduler claims the row before it fires, so the peer's tick finds nothing to do) and exactly ONE replica holds the leader lock
// (`kubeclaw-coordinator-singleton`, a session advisory lock, visible in `pg_locks`). Three schedules in three conversations are made
// due at once and, after all have fired and two scheduler ticks of each replica have passed, each has exactly one `scheduled` turn
// row and exactly one allow `authz_audit` row for `schedule:<id>`. The outcome is the assertion; the forced-race proofs are the
// coordinator integration tests.
//
// The test switches the Deployment to two active replicas itself (`support::replicas::ensure_active_replicas`) and restores single
// mode when it ends, or runs as is on a profile made with `KUBECLAW_E2E_COORDINATOR_REPLICAS=2 ./cluster-up.sh`. The adapter attaches
// straight to pod 0 (the Service would pick either replica); which replica fires is not asserted.
//
// COMPILE ONLY from an implementer's session -- the coordinator session runs it. Needs a coordinator image with the R4 singletons
// (a `cluster-refresh.sh` after building the images).
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` and `--test-threads=1`, like every suite in this directory.
mod support;

use std::time::Duration;

use anyhow::{bail, Context, Result};
use support::replicas::{ensure_active_replicas, port_forward_to_pod};
use support::*;

const USER: &str = "replica-singletons-user";
/// The channel-native identity the fixture links to `USER` (fixed by `seed-e2e-fixture`).
const NATIVE_USER: &str = "e2e-user";
const CHANNEL: &str = "replica-singletons-http";
const CONVERSATIONS: [&str; 3] = ["conv-single-1", "conv-single-2", "conv-single-3"];
/// Created this far ahead, so no slow cluster fires them before all three are made due together.
const FIRE_LEAD: i64 = 900;
/// More than two scheduler ticks (5 s) of each replica: a second firing by the peer would show by then.
const SETTLE: Duration = Duration::from_secs(15);
const LOCK_NAME: &str = "kubeclaw-coordinator-singleton";

fn schedule_args(fire_at: chrono::DateTime<chrono::Utc>, which: usize) -> String {
    serde_json::json!({
        "payload": format!("CALL_TOOL:http_get:{{\"path\":\"/get?which=single{which}\"}}"),
        "at": fire_at.to_rfc3339(),
    })
    .to_string()
}

/// Creates a schedule from `conversation` and returns its id (parsed from the tool result the mock LLM echoes).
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

/// Removes this test's schedules (their `schedule-invoke-*` roles), turns, audit rows and outbound rows, at start and on drop. A
/// failed statement is reported, not swallowed.
struct Cleanup(Vec<String>);

impl Cleanup {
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
        let mut statements = vec![
            format!(
                "DELETE FROM role WHERE EXISTS (SELECT 1 FROM ({matching}) m \
                 WHERE role.name LIKE 'schedule-invoke-' || m.id::text || '-%')"
            ),
            format!("DELETE FROM schedule WHERE {scope} OR {tracked}"),
            format!("DELETE FROM turn WHERE channel_instance_id = '{CHANNEL}'"),
            format!("DELETE FROM channel_outbound WHERE channel_instance_id = '{CHANNEL}'"),
        ];
        if !self.0.is_empty() {
            let ids = self.0.join("','");
            statements.push(format!(
                "DELETE FROM authz_audit WHERE resource IN (SELECT 'schedule:' || x FROM unnest(ARRAY['{ids}']) x)"
            ));
        }
        for sql in statements {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("replica_singletons cleanup failed ({sql}): {e:#}");
            }
        }
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        self.sweep();
    }
}

/// Granted session advisory locks on the singleton key in this database (`classid`/`objid` are the key's high and low 32 bits).
fn lock_holders() -> Result<String> {
    Ok(psql_scalar(&format!(
        "SELECT count(*) FROM pg_locks l, (SELECT hashtextextended('{LOCK_NAME}', 0) AS k) key \
         WHERE l.locktype = 'advisory' AND l.granted \
           AND l.database = (SELECT oid FROM pg_database WHERE datname = current_database()) \
           AND l.classid::bigint = (key.k >> 32) & 4294967295 AND l.objid::bigint = key.k & 4294967295"
    ))?
    .trim()
    .to_string())
}

fn count(sql: String) -> Result<String> {
    Ok(psql_scalar(&sql)?.trim().to_string())
}

#[test]
fn a_due_schedule_fires_exactly_once_across_two_replicas_and_exactly_one_replica_leads(
) -> Result<()> {
    ensure_control_plane()?;
    // Declared first, so it is dropped last: single mode is restored after everything else is torn down.
    let replicas = ensure_active_replicas(2)?;
    let _ring = shared_ring();
    let credential = seed_e2e_fixture(
        CHANNEL,
        USER,
        &["kubeclaw/schedule_turn", "http_get"],
        &[("http_get", "tool-http-get:e2e", "echo-passthrough")],
    )?;
    let credential_file = write_temp_credential("replica-singletons", &credential);
    let mut cleanup = Cleanup(Vec::new());
    cleanup.sweep(); // pre-clean: a crashed earlier run must not leak into this one

    let binary = channel_http_binary()?;
    let pf = port_forward_to_pod(&replicas.pods[0], 9000)?;
    let adapter = ChannelHttpProcess::start(
        &binary,
        &format!("http://127.0.0.1:{}", pf.local_port),
        CHANNEL,
        &credential_file,
    )?;

    let fire_at = chrono::Utc::now() + chrono::Duration::seconds(FIRE_LEAD);
    let mut ids = Vec::new();
    for (i, conv) in CONVERSATIONS.iter().enumerate() {
        let id = create(
            &adapter,
            conv,
            &format!("single-{i}"),
            &schedule_args(fire_at, i),
        )?;
        cleanup.0.push(id.clone());
        ids.push(id);
    }

    // All three due at once, so both replicas see them on the same ticks.
    let id_list = ids.join("','");
    psql_scalar(&format!(
        "UPDATE schedule SET next_fire_at = now() - interval '1 minute' WHERE id IN ('{id_list}')"
    ))?;
    let describe = || {
        format!(
            "rows {:?}",
            psql_scalar(&format!(
                "SELECT id || ' last_turn=' || coalesce(last_turn_id::text, '-') || ' failed=' || coalesce(failed_reason, '-') FROM schedule WHERE id IN ('{id_list}')"
            ))
        )
    };
    wait_until(
        "all three schedules having fired",
        Duration::from_secs(90),
        Duration::from_secs(2),
        || {
            let fired = count(format!(
                "SELECT count(*) FROM schedule WHERE id IN ('{id_list}') AND last_turn_id IS NOT NULL"
            ))?;
            Ok((fired == "3").then_some(()))
        },
        describe,
    )?;
    // Two scheduler ticks of each replica: a double firing would have produced its second turn and audit row by now.
    std::thread::sleep(SETTLE);

    for (id, conv) in ids.iter().zip(CONVERSATIONS) {
        let turns = count(format!(
            "SELECT count(*) FROM turn WHERE channel_instance_id = '{CHANNEL}' AND conversation_ref = '{conv}' AND kind = 'scheduled'"
        ))?;
        assert_eq!(
            turns, "1",
            "schedule {id} produced {turns} scheduled turn row(s) in {conv}"
        );
        let allows = count(format!(
            "SELECT count(*) FROM authz_audit WHERE resource = 'schedule:{id}' AND verdict = 'allow'"
        ))?;
        assert_eq!(allows, "1", "schedule {id} has {allows} allow audit row(s)");
    }

    // Both replicas must have lived through the whole test, or "once" and "one leader" would pass vacuously.
    assert_eq!(replicas.pods.len(), 2, "two coordinator pods expected");
    let alive = count(
        "SELECT count(*) FROM coordinator_instance WHERE stopped_at IS NULL AND last_seen_at > now() - interval '15 seconds'"
            .to_string(),
    )?;
    assert_eq!(alive, "2", "both replicas must still be alive, got {alive}");

    let holders = lock_holders()?;
    assert_eq!(
        holders, "1",
        "exactly one session holds the leader lock while both replicas run, got {holders}"
    );
    Ok(())
}

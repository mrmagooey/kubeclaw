//! HA R2 Task 5 (docs/specs/2026-12-11-v2-coordinator-ha.md section 8 item 13): every turn-attributed writer carries the turn's fence or
//! sits behind owner admission. Real Postgres. The successor of a fenced turn is simulated by SQL (a takeover and its own rows); the
//! usage ledger is class X (W45) and is not asserted here. Process-global state (metrics, the shared log buffer) is read as deltas or
//! filtered by ids, and every test takes `SERIAL`.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{gated, grant_both, insert_channel, insert_user, rich_deps, turn_ctx, RecordingSink};
use kubeclaw_coordinator::ids::TurnId;
use kubeclaw_coordinator::llm::{CompletionRequest, CompletionStream, LlmProvider, StreamEvent};
use kubeclaw_coordinator::turn::durable::{running_row, spawn_lease_loop_with, TurnRowGuard};
use kubeclaw_coordinator::turn::lease::{LeaseClock, LeaseTiming};
use kubeclaw_coordinator::turn::live::LiveTurns;
use kubeclaw_coordinator::turn::{OutboundRich, OutboundSink, TurnContext, TurnDeps};
use kubeclaw_coordinator::{run_turn, FakeCapability, RouteOutcome};
use kubeclaw_store::conversation::append_message_fenced;
use kubeclaw_store::fence::{is_fenced, Fence};
use kubeclaw_store::turn::{self as turn_store, EndReason, TurnKind, TurnState};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

const CHAN: &str = "chan-1";
const LEASE: Duration = Duration::from_secs(60);
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct World {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    deps: Arc<TurnDeps>,
    sink: Arc<RecordingSink>,
    started: tokio::sync::mpsc::UnboundedReceiver<usize>,
    release: Arc<tokio::sync::Semaphore>,
    clock: Arc<LeaseClock>,
    owner: Uuid,
    ctx: TurnContext,
    alice: kubeclaw_store::PrincipalId,
}

async fn world_with(clock: Arc<LeaseClock>, llm: Option<Arc<dyn LlmProvider>>) -> World {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await;
    insert_channel(&pool, CHAN).await;
    grant_both(&pool, &alice, CHAN, "capability:echo").await;
    let (gate, started, release) = gated();
    let llm: Arc<dyn LlmProvider> = llm.unwrap_or(gate);
    let sink = Arc::new(RecordingSink::default());
    let mut deps = rich_deps(
        pool.clone(),
        llm,
        Arc::new(FakeCapability::new(vec![], Default::default())),
        sink.clone(),
    );
    deps.live_turns = Arc::new(LiveTurns::with_lease_clock(clock.clone()));
    let ctx = turn_ctx(&pool, alice, CHAN, "c1").await;
    let owner = deps.background.instance_id();
    World {
        pool,
        _g: g,
        deps: Arc::new(deps),
        sink,
        started,
        release,
        clock,
        owner,
        ctx,
        alice,
    }
}

async fn world() -> World {
    world_with(Arc::new(LeaseClock::default()), None).await
}

/// Waits until the turn has called the model, keeping `clock` confirmed meanwhile so that a short test clock cannot lapse (and fence
/// or stop the turn) before the model call on a loaded runner. Bounded: panics if the turn ends first or the deadline passes.
async fn reached_model(
    started: &mut tokio::sync::mpsc::UnboundedReceiver<usize>,
    clock: &LeaseClock,
    turn: &tokio::task::JoinHandle<anyhow::Result<RouteOutcome>>,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        clock.confirm(tokio::time::Instant::now());
        match tokio::time::timeout(Duration::from_millis(20), started.recv()).await {
            Ok(Some(_)) => return,
            Ok(None) => {
                panic!("the model's start channel closed before the turn reached the model")
            }
            Err(_) => {}
        }
        assert!(
            !turn.is_finished(),
            "the turn ended before it reached the model"
        );
        assert!(
            tokio::time::Instant::now() < deadline,
            "the turn did not reach the model within 60 s"
        );
    }
}

fn turn_id(w: &World) -> Uuid {
    w.ctx.turn_id.0.parse().unwrap()
}

async fn ctx_again(w: &World) -> TurnContext {
    let mut c = turn_ctx(&w.pool, w.alice, CHAN, "c1").await;
    c.turn_id = TurnId(w.ctx.turn_id.0.clone());
    c
}

/// The row this process holds: running, owned by the deps' instance, execution `execution`.
async fn insert_row(w: &World, execution: i32) {
    let row = running_row(
        w.owner,
        TurnKind::Inbound,
        turn_id(w),
        CHAN,
        "c1",
        w.ctx.principal.0,
        w.ctx.conversation.0,
        "src".into(),
    );
    let mut conn = w.pool.acquire().await.unwrap();
    turn_store::insert_running(&mut conn, &row).await.unwrap();
    drop(conn);
    if execution > 0 {
        sqlx::query("UPDATE turn SET execution = $2 WHERE id = $1")
            .bind(turn_id(w))
            .bind(execution)
            .execute(&w.pool)
            .await
            .unwrap();
    }
}

fn spawn_turn(
    w: &World,
    ctx: TurnContext,
) -> tokio::task::JoinHandle<anyhow::Result<RouteOutcome>> {
    let deps = w.deps.clone();
    // A short test clock is created before the database is cloned and the fixture seeded, which can take seconds on a loaded
    // runner: start its allowance now, as a renewal that has just succeeded.
    w.clock.confirm(tokio::time::Instant::now());
    tokio::spawn(async move { run_turn(&deps, ctx, Some("go".into()), Vec::new()).await })
}

async fn row_of(pool: &PgPool, id: Uuid) -> turn_store::TurnRow {
    turn_store::get(pool, id).await.unwrap().unwrap()
}

async fn rows_of(pool: &PgPool, sql: &str) -> Vec<(String, String)> {
    sqlx::query_as(sql).fetch_all(pool).await.unwrap()
}

async fn messages(w: &World) -> Vec<(String, String)> {
    rows_of(
        &w.pool,
        &format!(
            "SELECT role, content::text FROM message WHERE conversation_id = '{}' ORDER BY id",
            w.ctx.conversation.0
        ),
    )
    .await
}

async fn snapshot(pool: &PgPool, table: &str) -> String {
    sqlx::query_scalar(&format!("SELECT COALESCE(jsonb_agg(to_jsonb(t) ORDER BY t::text), '[]'::jsonb)::text FROM {table} t"))
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_fenced_turn_writes_no_transcript_or_end_row_and_the_successor_turn_is_unaffected() {
    let _s = SERIAL.lock().await;
    let mut w = world().await;
    insert_row(&w, 0).await;
    let turn = spawn_turn(&w, ctx_again(&w).await);
    reached_model(&mut w.started, &w.clock, &turn).await;
    // A's own user row is written already. The successor takes the row over and writes its own assistant row.
    let taker = Uuid::new_v4();
    assert!(turn_store::take_over(&w.pool, turn_id(&w), taker, LEASE)
        .await
        .unwrap());
    let successor = Fence {
        turn: turn_id(&w),
        owner: taker,
        execution: 1,
    };
    append_message_fenced(
        &w.pool,
        w.ctx.conversation,
        "assistant",
        &json!([{"type": "text", "text": "successor"}]),
        None,
        None,
        Some(&successor),
    )
    .await
    .unwrap();
    w.release.add_permits(1);
    let e = tokio::time::timeout(Duration::from_secs(10), turn)
        .await
        .expect("the turn ends")
        .unwrap()
        .expect_err("a fenced turn returns an error");
    assert!(is_fenced(&e), "{e:?}");
    let roles: Vec<String> = messages(&w).await.into_iter().map(|(r, _)| r).collect();
    assert_eq!(
        roles,
        ["user", "assistant"],
        "A wrote nothing after the takeover"
    );
    assert!(
        messages(&w).await[1].1.contains("successor"),
        "the only assistant row is the successor's"
    );
    let row = row_of(&w.pool, turn_id(&w)).await;
    assert_eq!(
        (row.owner_instance, row.execution, row.state),
        (taker, 1, TurnState::Running),
        "the row is the taker's, unchanged"
    );
    assert!(w.sink.ends().is_empty(), "no End was sent");
}

#[tokio::test]
async fn a_guarded_write_rejects_after_takeover_when_self_stop_and_renewals_are_off() {
    let _s = SERIAL.lock().await;
    // No lease loop, and the self-stop timer is off: only the guarded writes can notice the takeover.
    let clock = Arc::new(LeaseClock::default());
    clock.disable_self_stop(true);
    let mut w = world_with(clock, None).await;
    insert_row(&w, 0).await;
    let turn = spawn_turn(&w, ctx_again(&w).await);
    reached_model(&mut w.started, &w.clock, &turn).await;
    let taker = Uuid::new_v4();
    assert!(turn_store::take_over(&w.pool, turn_id(&w), taker, LEASE)
        .await
        .unwrap());
    w.release.add_permits(1);
    let e = tokio::time::timeout(Duration::from_secs(10), turn)
        .await
        .expect("the reply write is rejected")
        .unwrap()
        .expect_err("fenced");
    assert!(is_fenced(&e), "{e:?}");
    assert_eq!(
        messages(&w).await.len(),
        1,
        "only A's user row, no reply row"
    );
    assert!(w.sink.ends().is_empty());
    let row = row_of(&w.pool, turn_id(&w)).await;
    assert_eq!((row.owner_instance, row.state), (taker, TurnState::Running));

    // The end write of the guard itself, with the fence it captured, is rejected the same way.
    let control = w.deps.turn_control.clone();
    let mut guard = TurnRowGuard::new(&w.pool, &control, Some(Fence::fresh(turn_id(&w), w.owner)));
    assert!(
        guard.end(EndReason::Completed).await.is_err(),
        "the end write is fenced"
    );
    assert_eq!(row_of(&w.pool, turn_id(&w)).await.state, TurnState::Running);
}

#[tokio::test]
async fn a_resumed_turn_writes_with_its_announced_epoch_and_the_old_execution_is_rejected() {
    let _s = SERIAL.lock().await;
    let mut w = world().await;
    insert_row(&w, 1).await; // the row recovery took over: execution 1, owned by this process
    w.deps.live_turns.expect_epoch(&w.ctx.turn_id.0, 1);
    let turn = spawn_turn(&w, ctx_again(&w).await);
    reached_model(&mut w.started, &w.clock, &turn).await;
    w.release.add_permits(1);
    tokio::time::timeout(Duration::from_secs(10), turn)
        .await
        .expect("the turn ends")
        .unwrap()
        .expect("the resumed execution passes every write");
    let roles: Vec<String> = messages(&w).await.into_iter().map(|(r, _)| r).collect();
    assert_eq!(roles, ["user", "assistant"]);
    let row = row_of(&w.pool, turn_id(&w)).await;
    assert_eq!(
        (row.state, row.end_reason, row.execution),
        (TurnState::Ended, Some(EndReason::Completed), 1)
    );
    assert_eq!(w.sink.ends().len(), 1);
    // The previous execution (epoch 0) of the same owner is rejected.
    let old = Fence {
        turn: turn_id(&w),
        owner: w.owner,
        execution: 0,
    };
    let r = append_message_fenced(
        &w.pool,
        w.ctx.conversation,
        "assistant",
        &json!("late"),
        None,
        None,
        Some(&old),
    )
    .await;
    assert!(is_fenced(&r.unwrap_err()));
    assert_eq!(messages(&w).await.len(), 2);
}

// ---------- recovery ----------

#[tokio::test]
async fn recovery_ends_a_lapsed_row_only_through_take_over() {
    use kubeclaw_coordinator::turn::recovery::{recover_pass, Recovery};
    let _s = SERIAL.lock().await;
    let w = world().await;
    let dead = Uuid::new_v4();
    let mut row = running_row(
        dead,
        TurnKind::Inbound,
        turn_id(&w),
        CHAN,
        "c1",
        w.ctx.principal.0,
        w.ctx.conversation.0,
        "src".into(),
    );
    row.source_ref = None;
    let mut conn = w.pool.acquire().await.unwrap();
    turn_store::insert_running(&mut conn, &row).await.unwrap();
    drop(conn);
    // Lapsed, and older than the recovery max age (so the periodic pass can only settle it).
    sqlx::query("UPDATE turn SET lease_until = now() - interval '10 seconds', created_at = now() - interval '2 hours' WHERE id = $1")
        .bind(turn_id(&w))
        .execute(&w.pool)
        .await
        .unwrap();
    let registry = Arc::new(kubeclaw_coordinator::ConnectionRegistry::new());
    let sink = Arc::new(kubeclaw_coordinator::RegistryOutboundSink::new(registry));
    sink.set_pool(w.pool.clone());
    let (llm, _started, _release) = gated();
    let deps = Arc::new(rich_deps(
        w.pool.clone(),
        llm,
        Arc::new(FakeCapability::new(vec![], Default::default())),
        sink.clone(),
    ));
    let rec = Recovery::new(deps.clone(), sink, Duration::from_secs(900));
    let counts = recover_pass(&rec).await.unwrap();
    assert_eq!(counts.interrupted, 1);
    let ended = row_of(&w.pool, turn_id(&w)).await;
    assert_eq!(
        (ended.state, ended.end_reason),
        (TurnState::Ended, Some(EndReason::Interrupted))
    );
    assert_eq!(
        (ended.owner_instance, ended.execution),
        (deps.background.instance_id(), 1),
        "taken over before it was ended"
    );
    // The dead owner's stale end, with the fence it started with, is rejected.
    let stale = turn_store::end(
        &w.pool,
        &Fence::fresh(turn_id(&w), dead),
        EndReason::Completed,
    )
    .await;
    assert!(
        matches!(stale, Err(kubeclaw_store::fence::FenceError::Fenced)),
        "{stale:?}"
    );
    assert_eq!(
        row_of(&w.pool, turn_id(&w)).await.end_reason,
        Some(EndReason::Interrupted)
    );
}

// ---------- callers of run_turn ----------

/// A trigger that hands every new row of `kind` to another owner at once, so the turn starts fenced.
async fn steal_new_rows_of(pool: &PgPool, kind: &str, taker: Uuid) {
    sqlx::query(&format!(
        "CREATE FUNCTION steal_row() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
         UPDATE turn SET owner_instance = '{taker}', execution = 1 WHERE id = NEW.id; RETURN NEW; END $$"
    ))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(&format!("CREATE TRIGGER steal AFTER INSERT ON turn FOR EACH ROW WHEN (NEW.kind = '{kind}') EXECUTE FUNCTION steal_row()"))
        .execute(pool)
        .await
        .unwrap();
}

fn error_lines_naming(ids: &[String]) -> Vec<String> {
    let buf = common::shared_log_buf();
    let text = String::from_utf8_lossy(&buf.lock().unwrap()).to_string();
    text.lines()
        .filter(|l| l.contains(" ERROR ") && ids.iter().any(|i| l.contains(i.as_str())))
        .map(str::to_string)
        .collect()
}

#[tokio::test]
async fn a_fenced_scheduled_turn_does_not_mark_the_schedule_failed_or_end_the_row_failed() {
    use kubeclaw_coordinator::schedule::{fire_due_schedules, FireOutcome};
    let _s = SERIAL.lock().await;
    let _ = common::shared_log_buf();
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (_principal, channel, schedule) = common::due_schedule_fixture(&pool).await;
    let taker = Uuid::new_v4();
    steal_new_rows_of(&pool, "scheduled", taker).await;
    let (llm, _started, _release) = gated();
    let sink = Arc::new(RecordingSink::default());
    let deps = Arc::new(rich_deps(
        pool.clone(),
        llm,
        Arc::new(FakeCapability::new(vec![], Default::default())),
        sink.clone(),
    ));
    let results = fire_due_schedules(&deps, chrono::Utc::now() + chrono::Duration::seconds(1))
        .await
        .unwrap();
    assert_eq!(results, vec![(schedule, FireOutcome::Ran)]);
    deps.turn_control
        .wait_idle(&kubeclaw_coordinator::turn::control::SlotKey::new(
            &channel,
            common::WATCH_CONV,
        ))
        .await;
    tokio::time::sleep(Duration::from_millis(300)).await; // the detached half logs and (before this task) ended the row
    let turn: Uuid = sqlx::query_scalar("SELECT id FROM turn WHERE kind = 'scheduled'")
        .fetch_one(&pool)
        .await
        .unwrap();
    let row = row_of(&pool, turn).await;
    assert_eq!(
        (row.owner_instance, row.state, row.end_reason),
        (taker, TurnState::Running, None),
        "the row stays the taker's: {row:?}"
    );
    let failed: Option<String> =
        sqlx::query_scalar("SELECT failed_reason FROM schedule WHERE id = $1")
            .bind(schedule.0)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(failed, None, "the schedule is not marked failed");
    assert!(sink.ends().is_empty(), "a fenced turn sent no End");
    assert_eq!(
        error_lines_naming(&[turn.to_string(), schedule.0.to_string()]),
        Vec::<String>::new(),
        "no error was logged"
    );
}

#[tokio::test]
async fn a_fenced_task_followup_leaves_the_task_pending_and_logs_no_error() {
    use kubeclaw_coordinator::task::task_tick;
    let _s = SERIAL.lock().await;
    let _ = common::shared_log_buf();
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let t = common::task_world(&pool, json!({"tasks": true}), true).await;
    let task = common::completed_task(
        &pool,
        t.principal,
        "c1",
        "scan-1",
        json!([{"type": "text", "text": "done"}]),
        false,
    )
    .await;
    let taker = Uuid::new_v4();
    steal_new_rows_of(&pool, "task_result", taker).await;
    let (llm, _started, _release) = gated();
    let sink = Arc::new(RecordingSink::default());
    let deps = Arc::new(rich_deps(
        pool.clone(),
        llm,
        Arc::new(FakeCapability::new(vec![], Default::default())),
        sink.clone(),
    ));
    task_tick(&deps).await;
    deps.turn_control
        .wait_idle(&kubeclaw_coordinator::turn::control::SlotKey::new(
            "chan-1", "c1",
        ))
        .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let turn: Uuid = sqlx::query_scalar("SELECT id FROM turn WHERE kind = 'task_result'")
        .fetch_one(&pool)
        .await
        .unwrap();
    let row = row_of(&pool, turn).await;
    assert_eq!(
        (row.owner_instance, row.state, row.end_reason),
        (taker, TurnState::Running, None),
        "{row:?}"
    );
    let delivery: String = sqlx::query_scalar("SELECT delivery_status FROM task WHERE id = $1")
        .bind(task.id.0)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(delivery, "pending", "the fenced follow-up injected nothing");
    assert!(sink.ends().is_empty());
    assert_eq!(
        error_lines_naming(&[turn.to_string(), task.id.0.to_string()]),
        Vec::<String>::new(),
        "no error was logged"
    );
}

// ---------- admission ----------

/// Answers its first call with one tool call once the gate opens, then plain text.
struct ToolOnceLlm {
    started: tokio::sync::mpsc::UnboundedSender<usize>,
    release: Arc<tokio::sync::Semaphore>,
    calls: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl LlmProvider for ToolOnceLlm {
    async fn complete(&self, _req: CompletionRequest) -> anyhow::Result<CompletionStream> {
        let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        let _ = self.started.send(n);
        self.release.acquire().await.expect("open").forget();
        let events = if n == 1 {
            vec![
                StreamEvent::ToolCall {
                    id: "tu-1".into(),
                    name: "echo__ping".into(),
                    arguments: json!({}),
                },
                StreamEvent::End {
                    stop_reason: "tool_use".into(),
                },
            ]
        } else {
            vec![
                StreamEvent::TextDelta("done".into()),
                StreamEvent::End {
                    stop_reason: "end_turn".into(),
                },
            ]
        };
        Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
    }
}

#[tokio::test]
async fn no_quota_audit_notice_or_task_row_is_written_by_a_turn_refused_at_admission() {
    let _s = SERIAL.lock().await;
    // A clock that goes stale while the model is gated; the self-stop timer is off, so the turn runs on to its first tool call.
    let clock = Arc::new(LeaseClock::new(Duration::from_millis(150)));
    clock.disable_self_stop(true);
    let (started_tx, mut started) = tokio::sync::mpsc::unbounded_channel();
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let llm: Arc<dyn LlmProvider> = Arc::new(ToolOnceLlm {
        started: started_tx,
        release: release.clone(),
        calls: Default::default(),
    });
    let w = world_with(clock, Some(llm)).await;
    sqlx::query("INSERT INTO quota_bucket (principal, kind, tokens, capacity, refill_per_second) VALUES ($1, 'tool_invocation', 5, 5, 0)")
        .bind(w.alice.0)
        .execute(&w.pool)
        .await
        .unwrap();
    insert_row(&w, 0).await;
    let turn = spawn_turn(&w, ctx_again(&w).await);
    reached_model(&mut started, &w.clock, &turn).await;
    tokio::time::sleep(Duration::from_millis(400)).await; // the lease clock is stale now
    let tables = ["quota_bucket", "authz_audit", "hook_notice", "task"];
    let mut before = Vec::new();
    for t in tables {
        before.push(snapshot(&w.pool, t).await);
    }
    release.add_permits(1);
    let e = tokio::time::timeout(Duration::from_secs(10), turn)
        .await
        .expect("the turn ends")
        .unwrap()
        .expect_err("refused at admission");
    assert!(is_fenced(&e), "{e:?}");
    for (t, b) in tables.iter().zip(before) {
        assert_eq!(snapshot(&w.pool, t).await, b, "{t} changed");
    }
    assert!(w.sink.ends().is_empty());
}

// ---------- the End path ----------

/// A sink recording the presence frames of a turn on top of the plain recording sink.
#[derive(Default)]
struct PresenceSink {
    inner: RecordingSink,
    presence: std::sync::Mutex<Vec<(String, bool)>>,
}

#[async_trait::async_trait]
impl OutboundSink for PresenceSink {
    fn bind_turn(&self, t: &str, i: &str) {
        self.inner.bind_turn(t, i)
    }
    async fn send_start(&self, t: &str, c: &str) -> anyhow::Result<()> {
        self.inner.send_start(t, c).await
    }
    async fn send_chunk(&self, t: &str, d: &str) -> anyhow::Result<()> {
        self.inner.send_chunk(t, d).await
    }
    async fn send_end(
        &self,
        t: &str,
        text: &str,
        e: Option<String>,
        r: OutboundRich,
    ) -> anyhow::Result<RouteOutcome> {
        self.inner.send_end(t, text, e, r).await
    }
    async fn send_end_coded(&self, t: &str, c: &str, m: &str) -> anyhow::Result<RouteOutcome> {
        self.inner.send_end_coded(t, c, m).await
    }
    async fn send_presence(&self, t: &str, typing: bool) -> anyhow::Result<()> {
        self.presence.lock().unwrap().push((t.to_string(), typing));
        Ok(())
    }
}

#[tokio::test]
async fn a_turn_fenced_at_the_end_admission_sends_no_typing_false_frame_and_no_end() {
    let _s = SERIAL.lock().await;
    let clock = Arc::new(LeaseClock::new(Duration::from_millis(150)));
    clock.disable_self_stop(true);
    let mut w = world_with(clock, None).await;
    let sink = Arc::new(PresenceSink::default());
    let mut deps = rich_deps(
        w.pool.clone(),
        gated_llm(&mut w),
        Arc::new(FakeCapability::new(vec![], Default::default())),
        sink.clone(),
    );
    deps.live_turns = w.deps.live_turns.clone();
    w.owner = deps.background.instance_id();
    w.deps = Arc::new(deps);
    insert_row(&w, 0).await;
    let turn = spawn_turn(&w, ctx_again(&w).await);
    reached_model(&mut w.started, &w.clock, &turn).await;
    // Taken over: the stale clock now says the truth, and the turn stays silent.
    assert!(
        turn_store::take_over(&w.pool, turn_id(&w), Uuid::new_v4(), LEASE)
            .await
            .unwrap()
    );
    tokio::time::sleep(Duration::from_millis(400)).await;
    w.release.add_permits(1);
    let e = tokio::time::timeout(Duration::from_secs(10), turn)
        .await
        .expect("the turn ends")
        .unwrap()
        .expect_err("fenced at admission");
    assert!(is_fenced(&e), "{e:?}");
    assert!(sink.inner.ends().is_empty(), "no End");
    assert!(
        sink.presence
            .lock()
            .unwrap()
            .iter()
            .all(|(_, typing)| *typing),
        "the indicator was abandoned: no typing=false frame, {:?}",
        sink.presence.lock().unwrap()
    );
    let row = row_of(&w.pool, turn_id(&w)).await;
    assert_eq!(row.state, TurnState::Running, "the row was left alone");
    assert_ne!(row.owner_instance, w.owner);
}

#[tokio::test]
async fn a_turn_stopped_only_by_a_stale_clock_at_the_end_with_its_row_still_ours_completes_normally_with_its_reply(
) {
    let _s = SERIAL.lock().await;
    let clock = Arc::new(LeaseClock::new(Duration::from_millis(1500)));
    clock.disable_self_stop(true);
    let mut w = world_with(clock, None).await;
    insert_row(&w, 0).await;
    let turn = spawn_turn(&w, ctx_again(&w).await);
    reached_model(&mut w.started, &w.clock, &turn).await;
    tokio::time::sleep(Duration::from_millis(1800)).await; // the clock is stale now; the end-of-turn row check then renews it, and the admission after it needs a window wider than a loaded runner's scheduling delay
    w.release.add_permits(1);
    let out = tokio::time::timeout(Duration::from_secs(10), turn)
        .await
        .expect("the turn ends")
        .unwrap();
    assert!(out.is_ok(), "{out:?}");
    let ends = w.sink.ends();
    assert_eq!(ends.len(), 1, "{ends:?}");
    assert_eq!(
        ends[0].code, None,
        "the turn's own End, not lease_lost: {ends:?}"
    );
    assert!(
        ends[0].error.is_none() && !ends[0].text.is_empty(),
        "{ends:?}"
    );
    let row = row_of(&w.pool, turn_id(&w)).await;
    assert_eq!(
        (row.state, row.end_reason),
        (TurnState::Ended, Some(EndReason::Completed))
    );
}

/// A fresh gated model for `w` (replaces its `started` and `release`).
fn gated_llm(w: &mut World) -> Arc<dyn LlmProvider> {
    let (llm, started, release) = gated();
    w.started = started;
    w.release = release;
    llm
}

#[tokio::test]
async fn a_fenced_live_turn_enqueues_no_end() {
    let _s = SERIAL.lock().await;
    let mut w = world().await;
    // The real sink over an `acks` instance: the End of a live turn is stored in `channel_outbound`.
    let registry = Arc::new(kubeclaw_coordinator::ConnectionRegistry::new());
    let sink = Arc::new(kubeclaw_coordinator::RegistryOutboundSink::new(
        registry.clone(),
    ));
    sink.set_pool(w.pool.clone());
    sink.set_live_turns(w.deps.live_turns.clone());
    registry.ensure_instance(CHAN);
    registry.set_instance_acks(CHAN, true);
    let (llm, started, release) = gated();
    w.started = started;
    w.release = release;
    let mut deps = rich_deps(
        w.pool.clone(),
        llm,
        Arc::new(FakeCapability::new(vec![], Default::default())),
        sink.clone(),
    );
    deps.live_turns = w.deps.live_turns.clone();
    w.owner = deps.background.instance_id();
    w.deps = Arc::new(deps);
    insert_row(&w, 0).await;
    sink.bind_turn(&w.ctx.turn_id.0, CHAN);
    let (trigger, shutdown) = kubeclaw_broker::shutdown::Shutdown::channel();
    let lp = spawn_lease_loop_with(
        w.pool.clone(),
        w.owner,
        shutdown,
        w.deps.live_turns.clone(),
        LeaseTiming {
            every: Duration::from_millis(50),
            timeout: Duration::from_secs(5),
        },
    );
    let turn = spawn_turn(&w, ctx_again(&w).await);
    reached_model(&mut w.started, &w.clock, &turn).await;
    let taker = Uuid::new_v4();
    assert!(turn_store::take_over(&w.pool, turn_id(&w), taker, LEASE)
        .await
        .unwrap());
    let e = tokio::time::timeout(Duration::from_secs(10), turn)
        .await
        .expect("the lease loop fences the turn")
        .unwrap()
        .expect_err("fenced");
    assert!(is_fenced(&e), "{e:?}");
    assert!(
        !kubeclaw_store::channel_outbound::exists_for_turn(&w.pool, CHAN, &w.ctx.turn_id.0)
            .await
            .unwrap(),
        "no End was stored"
    );
    // The sink alone: a live registration that was fenced admits nothing, whatever the caller does next.
    let _guard = w
        .deps
        .live_turns
        .register("zombie", w.ctx.principal, 0, 1)
        .unwrap();
    assert!(w.deps.live_turns.fence_turn("zombie"));
    registry.ensure_instance(CHAN);
    sink.bind_turn("zombie", CHAN);
    let out = sink
        .send_end("zombie", "late", None, OutboundRich::default())
        .await
        .unwrap();
    assert_eq!(out, RouteOutcome::Dropped);
    assert!(
        !kubeclaw_store::channel_outbound::exists_for_turn(&w.pool, CHAN, "zombie")
            .await
            .unwrap()
    );
    trigger.fire();
    lp.await.unwrap();
    release_unused(&w);
}

fn release_unused(w: &World) {
    w.release.add_permits(1);
}

#[tokio::test]
async fn the_live_end_is_sent_after_the_row_ended() {
    // W32 ordering rule: the fenced `end` row write comes before the End is enqueued, so a sink that looks at the row when the End
    // arrives sees it already ended.
    struct RowProbe {
        pool: PgPool,
        seen: std::sync::Mutex<Option<TurnState>>,
        inner: RecordingSink,
    }
    #[async_trait::async_trait]
    impl OutboundSink for RowProbe {
        fn bind_turn(&self, _: &str, _: &str) {}
        async fn send_start(&self, _: &str, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn send_chunk(&self, _: &str, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn send_end(
            &self,
            t: &str,
            text: &str,
            e: Option<String>,
            r: OutboundRich,
        ) -> anyhow::Result<RouteOutcome> {
            let id: Uuid = t.parse().unwrap();
            *self.seen.lock().unwrap() = Some(
                turn_store::get(&self.pool, id)
                    .await
                    .unwrap()
                    .unwrap()
                    .state,
            );
            self.inner.send_end(t, text, e, r).await
        }
        async fn send_end_coded(&self, t: &str, c: &str, m: &str) -> anyhow::Result<RouteOutcome> {
            self.inner.send_end_coded(t, c, m).await
        }
    }
    let _s = SERIAL.lock().await;
    let mut w = world().await;
    let probe = Arc::new(RowProbe {
        pool: w.pool.clone(),
        seen: Default::default(),
        inner: RecordingSink::default(),
    });
    let llm = gated_llm(&mut w);
    let mut deps = rich_deps(
        w.pool.clone(),
        llm,
        Arc::new(FakeCapability::new(vec![], Default::default())),
        probe.clone(),
    );
    deps.live_turns = w.deps.live_turns.clone();
    w.owner = deps.background.instance_id();
    w.deps = Arc::new(deps);
    insert_row(&w, 0).await;
    let turn = spawn_turn(&w, ctx_again(&w).await);
    reached_model(&mut w.started, &w.clock, &turn).await;
    w.release.add_permits(1);
    tokio::time::timeout(Duration::from_secs(10), turn)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        *probe.seen.lock().unwrap(),
        Some(TurnState::Ended),
        "the End arrived before the row ended"
    );
}

// ---------- the atomic row end and stored End of an `acks` instance ----------

/// The real sink over an `acks` instance, with the turn's row inserted and bound; returns the sink, the fence of the row and the turn id.
async fn acks_sink(
    w: &World,
) -> (
    Arc<kubeclaw_coordinator::RegistryOutboundSink>,
    Fence,
    String,
) {
    let registry = Arc::new(kubeclaw_coordinator::ConnectionRegistry::new());
    let sink = Arc::new(kubeclaw_coordinator::RegistryOutboundSink::new(
        registry.clone(),
    ));
    sink.set_pool(w.pool.clone());
    sink.set_live_turns(w.deps.live_turns.clone());
    registry.ensure_instance(CHAN);
    registry.set_instance_acks(CHAN, true);
    insert_row(w, 0).await;
    let id = w.ctx.turn_id.0.clone();
    sink.bind_turn(&id, CHAN);
    sink.send_start(&id, "c1").await.unwrap();
    (sink, Fence::fresh(turn_id(w), w.owner), id)
}

async fn stored(w: &World) -> bool {
    kubeclaw_store::channel_outbound::exists_for_turn(&w.pool, CHAN, &w.ctx.turn_id.0)
        .await
        .unwrap()
}

#[tokio::test]
async fn an_acks_end_and_the_ended_row_commit_together_or_neither_does() {
    let _s = SERIAL.lock().await;
    // Both commit.
    let w = world().await;
    let (sink, fence, id) = acks_sink(&w).await;
    assert!(sink.stage_end(&id, fence, EndReason::Completed));
    sink.send_end(&id, "hi", None, OutboundRich::default())
        .await
        .unwrap();
    assert!(stored(&w).await, "the End was stored");
    assert_eq!(
        row_of(&w.pool, turn_id(&w)).await.state,
        TurnState::Ended,
        "the row ended in the same transaction"
    );
    // Neither: the enqueue fails, so the row end rolls back and the row stays `running` for recovery.
    let w = world().await;
    let (sink, fence, id) = acks_sink(&w).await;
    sqlx::query("CREATE FUNCTION boom() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'boom'; END $$")
        .execute(&w.pool)
        .await
        .unwrap();
    sqlx::query("CREATE TRIGGER boom BEFORE INSERT ON channel_outbound FOR EACH ROW EXECUTE FUNCTION boom()")
        .execute(&w.pool)
        .await
        .unwrap();
    assert!(sink.stage_end(&id, fence, EndReason::Completed));
    sink.send_end(&id, "hi", None, OutboundRich::default())
        .await
        .unwrap();
    assert!(!stored(&w).await, "no End was stored");
    assert_eq!(
        row_of(&w.pool, turn_id(&w)).await.state,
        TurnState::Running,
        "the row end rolled back with the failed enqueue"
    );
}

/// Takes the row over (SQL) the moment the turn stages its end: after the body, before the end write.
struct TakeoverOnStage {
    inner: Arc<kubeclaw_coordinator::RegistryOutboundSink>,
    pool: PgPool,
    taker: Uuid,
}

#[async_trait::async_trait]
impl OutboundSink for TakeoverOnStage {
    fn bind_turn(&self, t: &str, i: &str) {
        self.inner.bind_turn(t, i)
    }
    async fn send_start(&self, t: &str, c: &str) -> anyhow::Result<()> {
        self.inner.send_start(t, c).await
    }
    async fn send_chunk(&self, t: &str, d: &str) -> anyhow::Result<()> {
        self.inner.send_chunk(t, d).await
    }
    async fn send_end(
        &self,
        t: &str,
        text: &str,
        e: Option<String>,
        r: OutboundRich,
    ) -> anyhow::Result<RouteOutcome> {
        self.inner.send_end(t, text, e, r).await
    }
    async fn send_end_coded(&self, t: &str, c: &str, m: &str) -> anyhow::Result<RouteOutcome> {
        self.inner.send_end_coded(t, c, m).await
    }
    fn instance_acks(&self, i: &str) -> bool {
        self.inner.instance_acks(i)
    }
    fn stage_end(&self, t: &str, fence: Fence, reason: EndReason) -> bool {
        let (pool, taker) = (self.pool.clone(), self.taker);
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(async move {
                turn_store::take_over(&pool, fence.turn, taker, LEASE)
                    .await
                    .unwrap();
            })
        });
        self.inner.stage_end(t, fence, reason)
    }
    fn take_end_fenced(&self, t: &str) -> bool {
        self.inner.take_end_fenced(t)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_takeover_between_the_body_and_the_end_stores_no_outbox_row_and_sends_no_end() {
    let _s = SERIAL.lock().await;
    let mut w = world().await;
    let registry = Arc::new(kubeclaw_coordinator::ConnectionRegistry::new());
    let real = Arc::new(kubeclaw_coordinator::RegistryOutboundSink::new(
        registry.clone(),
    ));
    real.set_pool(w.pool.clone());
    real.set_live_turns(w.deps.live_turns.clone());
    registry.ensure_instance(CHAN);
    registry.set_instance_acks(CHAN, true);
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    registry.attach(CHAN.to_string(), Default::default(), tx, "h".to_string());
    let taker = Uuid::new_v4();
    let sink = Arc::new(TakeoverOnStage {
        inner: real.clone(),
        pool: w.pool.clone(),
        taker,
    });
    let llm = gated_llm(&mut w);
    let mut deps = rich_deps(
        w.pool.clone(),
        llm,
        Arc::new(FakeCapability::new(vec![], Default::default())),
        sink,
    );
    deps.live_turns = w.deps.live_turns.clone();
    w.owner = deps.background.instance_id();
    w.deps = Arc::new(deps);
    insert_row(&w, 0).await;
    real.bind_turn(&w.ctx.turn_id.0, CHAN);
    let turn = spawn_turn(&w, ctx_again(&w).await);
    reached_model(&mut w.started, &w.clock, &turn).await;
    w.release.add_permits(1);
    let e = tokio::time::timeout(Duration::from_secs(10), turn)
        .await
        .expect("the turn ends")
        .unwrap()
        .expect_err("fenced");
    assert!(is_fenced(&e), "{e:?}");
    assert!(!stored(&w).await, "no outbox row");
    while let Ok(m) = rx.try_recv() {
        assert!(
            !matches!(
                m.unwrap().payload,
                Some(kubeclaw_proto::channel::coordinator_msg::Payload::OutboundEnd(_))
            ),
            "an End reached the adapter"
        );
    }
    let row = row_of(&w.pool, turn_id(&w)).await;
    assert_eq!((row.owner_instance, row.state), (taker, TurnState::Running));
}

#[tokio::test]
async fn guard_audit_rows_are_written_only_under_owner_admission() {
    use kubeclaw_coordinator::turn::hooks::{write_guard_audits, GuardAudit, GuardReason};
    let _s = SERIAL.lock().await;
    let w = world().await;
    let audits = [GuardAudit {
        capability: "echo".into(),
        reason: GuardReason::TurnDenied,
    }];
    let count = || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM authz_audit")
            .fetch_one(&w.pool)
            .await
            .unwrap()
    };
    let base = count().await;
    let mut guard = w
        .deps
        .live_turns
        .register(&w.ctx.turn_id.0, w.ctx.principal, 0, 1)
        .unwrap();
    write_guard_audits(&w.deps, &w.ctx, &audits).await;
    assert_eq!(
        count().await,
        base + 1,
        "an admitted turn writes its audit row"
    );
    assert!(w.deps.live_turns.fence_turn(&w.ctx.turn_id.0));
    write_guard_audits(&w.deps, &w.ctx, &audits).await;
    assert_eq!(count().await, base + 1, "a fenced turn writes none");
    let _ = &mut guard;
}

// ---------- a self-stopped turn whose row is still its own ----------

/// A short lease clock (the self-stop fires after `allowed`) whose row check gives up after `recheck`.
fn stalling_clock(allowed: Duration, recheck: Duration) -> Arc<LeaseClock> {
    Arc::new(LeaseClock::new(allowed).with_recheck_bound(recheck))
}

#[tokio::test]
async fn a_turn_whose_renewals_stalled_while_its_row_is_still_ours_ends_interrupted_with_an_end() {
    let _s = SERIAL.lock().await;
    // No lease loop: nothing confirms the clock, so the turn self-stops after 300 ms (`LeaseLost`).
    let mut w = world_with(
        stalling_clock(Duration::from_millis(300), Duration::from_secs(5)),
        None,
    )
    .await;
    insert_row(&w, 0).await;
    let turn = spawn_turn(&w, ctx_again(&w).await);
    reached_model(&mut w.started, &w.clock, &turn).await;
    let out = tokio::time::timeout(Duration::from_secs(10), turn)
        .await
        .expect("the turn ends")
        .unwrap();
    assert!(
        out.is_ok(),
        "an ordinary ending, not a fenced error: {out:?}"
    );
    let ends = w.sink.ends();
    assert_eq!(ends.len(), 1, "{ends:?}");
    assert_eq!(
        ends[0].code.as_deref(),
        Some(kubeclaw_coordinator::turn::LEASE_LOST_CODE)
    );
    let row = row_of(&w.pool, turn_id(&w)).await;
    assert_eq!(
        (row.state, row.end_reason, row.owner_instance),
        (TurnState::Ended, Some(EndReason::Interrupted), w.owner),
        "{row:?}"
    );
}

#[tokio::test]
async fn a_self_stopped_turn_whose_row_was_taken_over_still_ends_silently() {
    let _s = SERIAL.lock().await;
    let mut w = world_with(
        stalling_clock(Duration::from_millis(400), Duration::from_secs(5)),
        None,
    )
    .await;
    insert_row(&w, 0).await;
    let turn = spawn_turn(&w, ctx_again(&w).await);
    reached_model(&mut w.started, &w.clock, &turn).await;
    let taker = Uuid::new_v4();
    assert!(turn_store::take_over(&w.pool, turn_id(&w), taker, LEASE)
        .await
        .unwrap());
    let e = tokio::time::timeout(Duration::from_secs(10), turn)
        .await
        .expect("the turn ends")
        .unwrap()
        .expect_err("fenced");
    assert!(is_fenced(&e), "{e:?}");
    assert!(w.sink.ends().is_empty(), "no End: {:?}", w.sink.ends());
    let row = row_of(&w.pool, turn_id(&w)).await;
    assert_eq!(
        (row.owner_instance, row.state),
        (taker, TurnState::Running),
        "{row:?}"
    );
}

#[tokio::test]
async fn a_self_stopped_turn_whose_database_never_answers_is_left_to_the_orphan_sweep() {
    let _s = SERIAL.lock().await;
    let mut w = world_with(
        stalling_clock(Duration::from_millis(300), Duration::from_millis(400)),
        None,
    )
    .await;
    insert_row(&w, 0).await;
    let turn = spawn_turn(&w, ctx_again(&w).await);
    reached_model(&mut w.started, &w.clock, &turn).await;
    // The database goes away: every row check fails until the bound.
    w.pool.close().await;
    let e = tokio::time::timeout(Duration::from_secs(15), turn)
        .await
        .expect("the turn ends")
        .unwrap()
        .expect_err("fenced");
    assert!(is_fenced(&e), "{e:?}");
    assert!(w.sink.ends().is_empty(), "no End from the turn itself");
    assert!(
        w.deps.live_turns.is_locally_fenced(&w.ctx.turn_id.0),
        "the orphan sweep is told to send the End"
    );
}

// ---------- a timed-out guarded write ----------

#[tokio::test]
async fn a_guarded_write_that_times_out_while_the_row_is_still_ours_is_a_plain_failure_with_an_end()
{
    let _s = SERIAL.lock().await;
    let mut w = world().await;
    // The turn's own pool times out lock waits after 300 ms, as a loaded database would.
    let slow_pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(4)
        .connect_with(
            w.pool
                .connect_options()
                .as_ref()
                .clone()
                .options([("lock_timeout", "300ms")]),
        )
        .await
        .unwrap();
    let mut deps = rich_deps(
        slow_pool,
        gated_llm(&mut w),
        Arc::new(FakeCapability::new(vec![], Default::default())),
        w.sink.clone(),
    );
    deps.live_turns = w.deps.live_turns.clone();
    w.owner = deps.background.instance_id();
    w.deps = Arc::new(deps);
    insert_row(&w, 0).await;
    let turn = spawn_turn(&w, ctx_again(&w).await);
    reached_model(&mut w.started, &w.clock, &turn).await;
    // Another connection holds the turn row (a writer that is slow, not a taker): every guarded write of the turn times out.
    let mut blocker = w.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM turn WHERE id = $1 FOR UPDATE")
        .bind(turn_id(&w))
        .fetch_one(&mut *blocker)
        .await
        .unwrap();
    w.release.add_permits(1);
    let out = tokio::time::timeout(Duration::from_secs(20), turn)
        .await
        .expect("the turn ends")
        .unwrap();
    assert!(
        !out.as_ref().is_err_and(is_fenced),
        "a slow database is not a lost turn: {out:?}"
    );
    assert_eq!(
        w.sink.ends().len(),
        1,
        "the user gets an End: {:?}",
        w.sink.ends()
    );
    blocker.rollback().await.unwrap();
}

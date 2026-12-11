//! HA R2 Task 4 (docs/specs/2026-12-11-v2-coordinator-ha.md HA-D2, HA-D11 rule 0b): the lease clock, the renewal timeout, the self-stop
//! and the `Fenced` turn ending, over a real database. The metrics are process-global: every test takes `SERIAL` and asserts deltas.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{gated, grant_both, insert_channel, insert_user, rich_deps, turn_ctx, RecordingSink};
use kubeclaw_coordinator::ids::TurnId;
use kubeclaw_coordinator::turn::durable::{running_row, spawn_lease_loop_with};
use kubeclaw_coordinator::turn::lease::{LeaseClock, LeaseTiming};
use kubeclaw_coordinator::turn::live::LiveTurns;
use kubeclaw_coordinator::turn::{TurnContext, TurnDeps};
use kubeclaw_coordinator::{run_turn, FakeCapability, RouteOutcome};
use kubeclaw_store::turn::{self as turn_store, TurnKind, TurnState};
use sqlx::PgPool;
use uuid::Uuid;

const CHAN: &str = "chan-1";
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
const FENCED: &str = "kubeclaw_turns_total{kind=\"inbound\",outcome=\"fenced\"}";

fn sample(series: &str) -> f64 {
    kubeclaw_coordinator::metrics::render_all()
        .lines()
        .find_map(|l| l.strip_prefix(series).and_then(|r| r.strip_prefix(' ')))
        .map_or(0.0, |v| v.parse().unwrap())
}

struct World {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    deps: Arc<TurnDeps>,
    sink: Arc<RecordingSink>,
    started: tokio::sync::mpsc::UnboundedReceiver<usize>,
    release: Arc<tokio::sync::Semaphore>,
    owner: Uuid,
    ctx: TurnContext,
    turn_id: String,
    alice: kubeclaw_store::PrincipalId,
}

async fn world(clock: Arc<LeaseClock>, capabilities: FakeCapability) -> World {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await;
    insert_channel(&pool, CHAN).await;
    grant_both(&pool, &alice, CHAN, "capability:echo").await;
    let (llm, started, release) = gated();
    let sink = Arc::new(RecordingSink::default());
    let mut deps = rich_deps(pool.clone(), llm, Arc::new(capabilities), sink.clone());
    deps.live_turns = Arc::new(LiveTurns::with_lease_clock(clock));
    let ctx = turn_ctx(&pool, alice, CHAN, "c1").await;
    let owner = deps.background.instance_id();
    let turn_id = ctx.turn_id.0.clone();
    World {
        pool,
        _g: g,
        deps: Arc::new(deps),
        sink,
        started,
        release,
        owner,
        ctx,
        turn_id,
        alice,
    }
}

/// A second context for the same conversation and turn id (`TurnContext` is not `Clone`), or under `id`.
async fn ctx_of(w: &World, id: Option<&str>) -> TurnContext {
    let mut c = turn_ctx(&w.pool, w.alice, CHAN, "c1").await;
    c.turn_id = TurnId(id.map_or_else(|| w.turn_id.clone(), str::to_string));
    c
}

fn turn_uuid(ctx: &TurnContext) -> Uuid {
    ctx.turn_id.0.parse().unwrap()
}

async fn insert_row(w: &World) {
    let row = running_row(
        w.owner,
        TurnKind::Inbound,
        turn_uuid(&w.ctx),
        CHAN,
        "c1",
        w.ctx.principal.0,
        w.ctx.conversation.0,
        "src".into(),
    );
    let mut conn = w.pool.acquire().await.unwrap();
    turn_store::insert_running(&mut conn, &row).await.unwrap();
}

fn lease_loop(
    w: &World,
    timing: LeaseTiming,
) -> (
    kubeclaw_broker::shutdown::Trigger,
    tokio::task::JoinHandle<()>,
) {
    let (trigger, shutdown) = kubeclaw_broker::shutdown::Shutdown::channel();
    let h = spawn_lease_loop_with(
        w.pool.clone(),
        w.owner,
        shutdown,
        w.deps.live_turns.clone(),
        timing,
    );
    (trigger, h)
}

fn spawn_turn(
    w: &World,
    ctx: TurnContext,
) -> tokio::task::JoinHandle<anyhow::Result<RouteOutcome>> {
    let deps = w.deps.clone();
    tokio::spawn(async move { run_turn(&deps, ctx, Some("go".into()), Vec::new()).await })
}

async fn count(pool: &PgPool, sql: &str, id: &str) -> i64 {
    sqlx::query_scalar(sql)
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn nothing_written(w: &World) {
    let conv = w.ctx.conversation.0.to_string();
    assert_eq!(
        count(
            &w.pool,
            "SELECT count(*) FROM message WHERE conversation_id::text = $1 AND role = 'assistant'",
            &conv
        )
        .await,
        0,
        "no assistant row"
    );
    assert_eq!(
        count(
            &w.pool,
            "SELECT count(*) FROM llm_usage WHERE turn_id::text = $1",
            &w.ctx.turn_id.0
        )
        .await,
        0,
        "no usage row"
    );
    assert!(w.sink.ends().is_empty(), "no End was sent");
}

#[tokio::test]
async fn a_turn_whose_row_was_taken_over_is_stopped_fenced_by_the_next_renewal() {
    let _s = SERIAL.lock().await;
    let mut w = world(
        Arc::new(LeaseClock::default()),
        FakeCapability::new(vec![], Default::default()),
    )
    .await;
    insert_row(&w).await;
    let (trigger, loop_h) = lease_loop(
        &w,
        LeaseTiming {
            every: Duration::from_millis(50),
            timeout: Duration::from_secs(5),
        },
    );
    let before = sample(FENCED);
    let turn = spawn_turn(&w, ctx_of(&w, None).await);
    w.started.recv().await.expect("the turn reached the model");
    let taker = Uuid::new_v4();
    assert!(
        turn_store::take_over(&w.pool, turn_uuid(&w.ctx), taker, Duration::from_secs(60))
            .await
            .unwrap()
    );
    let r = tokio::time::timeout(Duration::from_secs(2), turn)
        .await
        .expect("the next renewal stops the turn")
        .unwrap();
    let e = r.expect_err("a fenced turn returns an error");
    assert!(kubeclaw_store::fence::is_fenced(&e), "{e:?}");
    let row = turn_store::get(&w.pool, turn_uuid(&w.ctx))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (row.owner_instance, row.state),
        (taker, TurnState::Running),
        "the row is untouched"
    );
    nothing_written(&w).await;
    assert_eq!(sample(FENCED) - before, 1.0);
    trigger.fire();
    loop_h.await.unwrap();
}

#[tokio::test]
async fn a_turn_whose_renewals_time_out_stops_itself_before_the_lease_lapses_and_ends_interrupted_once_the_database_answers(
) {
    let _s = SERIAL.lock().await;
    let mut w = world(
        Arc::new(LeaseClock::new(Duration::from_millis(400))),
        FakeCapability::new(vec![], Default::default()),
    )
    .await;
    insert_row(&w).await;
    let (trigger, loop_h) = lease_loop(
        &w,
        LeaseTiming {
            every: Duration::from_millis(50),
            timeout: Duration::from_millis(100),
        },
    );
    let turn = spawn_turn(&w, ctx_of(&w, None).await);
    w.started.recv().await.expect("the turn reached the model");
    // Every renewal now blocks behind this lock and times out; so does the turn's own row check (the database does not answer).
    let mut locker = w.pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE turn IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *locker)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(
        !turn.is_finished(),
        "the stopped turn waits for the database before it decides how to end"
    );
    assert!(
        w.sink.ends().is_empty(),
        "nothing is sent while the row is unknown"
    );
    // The database answers: the row is still this process's, so the turn ends `interrupted` with an End, not silently.
    locker.rollback().await.unwrap();
    let r = tokio::time::timeout(Duration::from_secs(10), turn)
        .await
        .expect("the turn ends once the database answers")
        .unwrap();
    assert!(r.is_ok(), "{r:?}");
    let row = turn_store::get(&w.pool, turn_uuid(&w.ctx))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (row.owner_instance, row.state, row.end_reason),
        (
            w.owner,
            TurnState::Ended,
            Some(kubeclaw_store::turn::EndReason::Interrupted)
        )
    );
    let ends = w.sink.ends();
    assert_eq!(ends.len(), 1, "{ends:?}");
    assert_eq!(
        ends[0].code.as_deref(),
        Some(kubeclaw_coordinator::turn::LEASE_LOST_CODE)
    );
    // The model's late answer writes nothing.
    w.release.add_permits(1);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let conv = w.ctx.conversation.0.to_string();
    assert_eq!(
        count(
            &w.pool,
            "SELECT count(*) FROM message WHERE conversation_id::text = $1 AND role = 'assistant'",
            &conv
        )
        .await,
        0,
        "no assistant row"
    );
    trigger.fire();
    loop_h.await.unwrap();
}

#[tokio::test]
async fn a_turn_without_a_durable_row_is_never_fenced() {
    let _s = SERIAL.lock().await;
    let mut w = world(
        Arc::new(LeaseClock::default()),
        FakeCapability::new(vec![], Default::default()),
    )
    .await;
    let (trigger, loop_h) = lease_loop(
        &w,
        LeaseTiming {
            every: Duration::from_millis(50),
            timeout: Duration::from_secs(5),
        },
    );
    for id in [Some("not-a-uuid"), None] {
        let turn = spawn_turn(&w, ctx_of(&w, id).await);
        w.started.recv().await.expect("the turn reached the model");
        tokio::time::sleep(Duration::from_millis(300)).await; // several renewal ticks while the turn runs
        w.release.add_permits(1);
        tokio::time::timeout(Duration::from_secs(5), turn)
            .await
            .expect("the turn finishes")
            .unwrap()
            .expect("a turn without a row completes");
    }
    assert_eq!(w.sink.ends().len(), 2);
    trigger.fire();
    loop_h.await.unwrap();
}

#[tokio::test]
async fn a_renewal_during_on_turn_post_does_not_fence_a_turn_that_ended_its_row() {
    let _s = SERIAL.lock().await;
    const POST: &str = "kubeclaw.on_turn_post";
    let cap = FakeCapability::new(vec![], Default::default())
        .with_endpoint_answer(
            "http://pa.test/mcp",
            POST,
            kubeclaw_coordinator::capability::CallResult {
                content: serde_json::json!([]),
                is_error: false,
                structured_content: None,
            },
            None,
        )
        .with_delay("http://pa.test/mcp", Duration::from_millis(700));
    let mut w = world(Arc::new(LeaseClock::default()), cap).await;
    common::seed_capability(&w.pool, "pa", "http://pa.test/mcp", &[POST]).await;
    let alice = w.alice;
    grant_both(&w.pool, &alice, CHAN, "capability:pa").await;
    insert_row(&w).await;
    let (trigger, loop_h) = lease_loop(
        &w,
        LeaseTiming {
            every: Duration::from_millis(50),
            timeout: Duration::from_secs(5),
        },
    );
    let before = sample(FENCED);
    let turn = spawn_turn(&w, ctx_of(&w, None).await);
    w.started.recv().await.expect("the turn reached the model");
    w.release.add_permits(1);
    // The row ends, then the (delayed) post hook runs through many renewal ticks.
    let id = turn_uuid(&w.ctx);
    let ended = async {
        loop {
            let row = turn_store::get(&w.pool, id).await.unwrap().unwrap();
            if row.state == TurnState::Ended {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), ended)
        .await
        .expect("the row ended");
    tokio::time::timeout(Duration::from_secs(5), turn)
        .await
        .expect("the turn finishes")
        .unwrap()
        .expect("the turn completes, not fenced");
    assert_eq!(sample(FENCED) - before, 0.0);
    assert_eq!(w.sink.ends().len(), 1);
    trigger.fire();
    loop_h.await.unwrap();
}

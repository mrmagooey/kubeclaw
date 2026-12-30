//! Process-level dead-owner recovery tests (HA R3, Task 5): REAL `kubeclaw-coordinator` binaries on one database, the model a stub
//! Anthropic server in this process whose first request is held until released. Replicas run the periodic recovery pass every 500 ms
//! (`KUBECLAW_UNSTABLE_RECOVERY_TICK_MS`). Nothing waits on timing: every wait polls a table, a metric or a log, with a deadline.

mod common;

use common::binary::Coordinator;
use common::llm_stub::LlmStub;
use common::process::{
    connect, insert_instance_and_user, replica_id, send_inbound, until, Adapter, START,
};
use kubeclaw_coordinator::turn::durable::{inbound_row, InboundTurnPayload};
use kubeclaw_store::conversation::{append_message, claim_or_load, Claimed};
use kubeclaw_store::fence::Fence;
use kubeclaw_store::turn::{self as turn_store, ResumePatch, ResumePhase};
use sqlx::PgPool;
use uuid::Uuid;

const COMPLETED: &str = "kubeclaw_turns_total{kind=\"inbound\",outcome=\"completed\"}";
const FENCED: &str = "kubeclaw_turns_total{kind=\"inbound\",outcome=\"fenced\"}";
const TURN_RECOVERY_OK: &str = "kubeclaw_loop_passes_total{loop=\"turn_recovery\",result=\"ok\"}";
const GATE_LINE: &str = "leaving resumable running rows to a newer ready replica";

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Replica environment: the stub as the model and a 500 ms recovery tick (honoured only with `KUBECLAW_UNSTABLE_TEST_HOOKS=1`, which
/// the launcher sets).
fn env(stub: &LlmStub, extra: &[(&'static str, &str)]) -> Vec<(&'static str, String)> {
    let mut e = vec![
        ("KUBECLAW_BROKER_ANTHROPIC_BASE_URL", stub.base_url()),
        ("KUBECLAW_UNSTABLE_RECOVERY_TICK_MS", "500".to_string()),
    ];
    e.extend(extra.iter().map(|(k, v)| (*k, v.to_string())));
    e
}

fn active(url: &str, env: &[(&'static str, String)]) -> Coordinator {
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    Coordinator::launch_active_with(url, &env)
}

fn single(url: &str, stub: &LlmStub) -> Coordinator {
    Coordinator::launch(
        url,
        &[("KUBECLAW_BROKER_ANTHROPIC_BASE_URL", &stub.base_url())],
    )
}

async fn ready_row(pool: &PgPool, id: Uuid) {
    until("the replica's ready_since", || async {
        sqlx::query_scalar::<_, bool>(
            "SELECT ready_since IS NOT NULL FROM coordinator_instance WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(pool)
        .await
        .unwrap()
        .filter(|r| *r)
    })
    .await;
}

/// A started, ready replica with its instance id.
async fn ready(pool: &PgPool, c: &mut Coordinator) -> Uuid {
    c.wait_ready(START);
    let id = replica_id(pool, &c.grpc).await;
    ready_row(pool, id).await;
    id
}

/// The one turn row: `(id, state, end_reason, owner, execution, resume_count)`.
type Row = (Uuid, String, Option<String>, Uuid, i32, i32);

async fn the_turn(pool: &PgPool) -> Option<Row> {
    sqlx::query_as(
        "SELECT id, state, end_reason, owner_instance, execution, resume_count FROM turn ORDER BY created_at LIMIT 1",
    )
    .fetch_optional(pool)
    .await
    .unwrap()
}

async fn epoch_now(pool: &PgPool) -> f64 {
    sqlx::query_scalar("SELECT extract(epoch from now())::float8")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn lease_epoch(pool: &PgPool, turn: Uuid) -> f64 {
    sqlx::query_scalar("SELECT extract(epoch from lease_until)::float8 FROM turn WHERE id = $1")
        .bind(turn)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// `(stopped_at IS NULL, age of last_seen_at in seconds)` of a replica's row.
async fn heartbeat(pool: &PgPool, id: Uuid) -> (bool, f64) {
    sqlx::query_as(
        "SELECT stopped_at IS NULL, extract(epoch from now() - last_seen_at)::float8 FROM coordinator_instance WHERE id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// A resumable `running` inbound row of a dead owner (random id, no instance row): its input is committed, its payload gone, its resume
/// record written, its lease lapsed (the seeding of `turn_resume_recovery.rs`).
async fn seed_resumable(pool: &PgPool, instance: &str, conv_ref: &str, user: Uuid) -> Uuid {
    let conv = match claim_or_load(pool, instance, conv_ref, user, true)
        .await
        .unwrap()
    {
        Claimed::Owned(row) => row.id,
        other => panic!("{other:?}"),
    };
    let input = append_message(
        pool,
        conv,
        "user",
        &serde_json::json!([{"type": "text", "text": "do the thing"}]),
        None,
    )
    .await
    .unwrap();
    let (id, dead) = (Uuid::new_v4(), Uuid::new_v4());
    let payload = InboundTurnPayload {
        owner_principal: user,
        owner_anon_subject: None,
        principal: user,
        idem: None,
        text: "gone".into(),
        attachments: vec![],
        weak_sender: None,
        direct: false,
        native_identity: "alice-native".into(),
        conversation_kind: 0,
        native_message_id: "native-1".into(),
        claim: true,
        verified_hash: "h".into(),
    };
    let new = inbound_row(dead, id, instance, conv_ref, user, &payload);
    let mut tx = pool.begin().await.unwrap();
    turn_store::admit_inbound_turn(&mut tx, instance, None, &new, true)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let fence = Fence::fresh(id, dead);
    turn_store::null_payload(pool, &fence).await.unwrap();
    turn_store::set_conversation_id(pool, &fence, conv.0)
        .await
        .unwrap();
    let patch = ResumePatch {
        phase: Some(ResumePhase::Input),
        input_last_id: Some(input),
        user_message_id: Some(input),
        direct: Some(false),
        conversation_kind: Some(0),
        native_identity: Some("alice-native".into()),
        ..Default::default()
    };
    assert!(turn_store::merge_resume(pool, &fence, &patch)
        .await
        .unwrap());
    id
}

/// A started turn on `a` held in the model: `(adapter, turn id, a's id, user)`.
async fn start_turn(
    pool: &PgPool,
    a: &mut Coordinator,
    stub: &LlmStub,
    chan: &str,
) -> (Adapter, Uuid, Uuid, Uuid) {
    let a_id = ready(pool, a).await;
    let user = insert_instance_and_user(pool, chan).await;
    let adapter = connect(&a.grpc, chan).await;
    send_inbound(&adapter, "conv-1", "k-1").await;
    stub.wait_calls(1).await;
    let (turn, state, _, owner, exec, resumes) =
        until("the running turn row", || async { the_turn(pool).await }).await;
    assert_eq!(
        (state.as_str(), owner, exec, resumes),
        ("running", a_id, 0, 0)
    );
    (adapter, turn, a_id, user)
}

/// A replica's count of completed inbound turns, once it shows one. The counter moves when the turn's execution returns, AFTER its row
/// ended and its End was sent (both of which the tests wait on first), and a scrape of a loaded replica can fail, so the read polls.
async fn completed(c: &Coordinator) -> f64 {
    until("the completed-turn counter", || async {
        c.metric(COMPLETED).filter(|n| *n > 0.0)
    })
    .await
}

fn logs(a: &Coordinator, b: &Coordinator) -> String {
    format!("A:\n{}\nB:\n{}", a.log(), b.log())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_killed_owners_turn_is_resumed_by_its_peer_before_its_lease_lapses() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = PgPool::connect(&url).await.unwrap();
    let stub = LlmStub::start().await;
    let e = env(&stub, &[]);
    let mut a = active(&url, &e);
    let mut b = active(&url, &e);
    let b_id = ready(&pool, &mut b).await;
    let (_adapter_a, turn, a_id, _) = start_turn(&pool, &mut a, &stub, "chan-k").await;
    let lease = lease_epoch(&pool, turn).await;

    a.kill9();
    let adapter = connect(&b.grpc, "chan-k").await;
    // The instant the owner first reads B, A's row still reads alive (stopped_at unset, heartbeat younger than the 15 s window) and the
    // lease has not lapsed: only the instance-lock probe can explain the takeover.
    let (hb, now) = until("B takes the turn over", || async {
        let (_, _, _, owner, _, _) = the_turn(&pool).await?;
        (owner == b_id).then_some(())?;
        Some((heartbeat(&pool, a_id).await, epoch_now(&pool).await))
    })
    .await;
    assert!(now < lease, "the lease had lapsed: {now} >= {lease}");
    assert!(hb.0, "A's row was stopped");
    assert!(hb.1 < 15.0, "A's heartbeat had aged: {}s", hb.1);
    until("B completes the resumed turn", || async {
        let (_, s, r, o, x, n) = the_turn(&pool).await?;
        ((s.as_str(), r.as_deref(), o, x, n) == ("ended", Some("completed"), b_id, 1, 1))
            .then_some(())
    })
    .await;
    assert_eq!(stub.calls(), 2, "A's held call and B's one resumed call");
    until("the adapter's End", || async {
        (!adapter.ends.lock().unwrap().is_empty()).then_some(())
    })
    .await;
    assert_eq!(*adapter.ends.lock().unwrap(), vec![turn.to_string()]);
    assert!(adapter.end_errors.lock().unwrap().is_empty());
    assert_eq!(completed(&b).await, 1.0, "{}", logs(&a, &b));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_live_peers_turns_and_approvals_are_never_claimed() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = PgPool::connect(&url).await.unwrap();
    let stub = LlmStub::start().await;
    let e = env(&stub, &[]);
    let mut a = active(&url, &e);
    let mut b = active(&url, &e);
    ready(&pool, &mut b).await;
    let (adapter, turn, a_id, user) = start_turn(&pool, &mut a, &stub, "chan-l").await;
    let approval = Uuid::new_v4();
    kubeclaw_store::approval_request::insert(
        &pool,
        &kubeclaw_store::approval_request::NewApproval {
            id: approval,
            principal: user,
            turn_id: turn.to_string(),
            channel_instance: "chan-l".into(),
            conversation_ref: "conv-1".into(),
            tool: "mail__send".into(),
            source: serde_json::json!({"kind": "capability"}),
            reasons: serde_json::json!([]),
            rewritten_by: None,
            arguments_sha256: "ab".repeat(32),
            rationale: None,
            expires_at: chrono::Utc::now() + chrono::Duration::minutes(5),
            required_resources: None,
            channel_code_hash: None,
            owner_subject: None,
        },
    )
    .await
    .unwrap();
    let turn_snap = || async {
        sqlx::query_scalar::<_, String>(
            "SELECT (to_jsonb(t) - 'lease_until')::text FROM turn t WHERE id = $1",
        )
        .bind(turn)
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    let approval_snap = || async {
        sqlx::query_scalar::<_, String>(
            "SELECT to_jsonb(r)::text FROM approval_request r WHERE id = $1",
        )
        .bind(approval)
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    let (turn_before, approval_before) = (turn_snap().await, approval_snap().await);

    let base = b.metric(TURN_RECOVERY_OK).unwrap_or(0.0);
    until("B completes six recovery passes", || async {
        (b.metric(TURN_RECOVERY_OK).unwrap_or(0.0) >= base + 6.0).then_some(())
    })
    .await;
    assert_eq!(turn_snap().await, turn_before, "{}", logs(&a, &b));
    assert_eq!(approval_snap().await, approval_before, "{}", logs(&a, &b));
    assert_eq!(stub.calls(), 1);

    stub.release_first();
    until("A completes its own turn", || async {
        let (_, s, r, o, x, n) = the_turn(&pool).await?;
        ((s.as_str(), r.as_deref(), o, x, n) == ("ended", Some("completed"), a_id, 0, 0))
            .then_some(())
    })
    .await;
    assert_eq!(b.metric(COMPLETED).unwrap_or(0.0), 0.0);
    until("the adapter's End", || async {
        (!adapter.ends.lock().unwrap().is_empty()).then_some(())
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_frozen_owner_is_recovered_when_its_heartbeat_ages_before_the_lease_lapses() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = PgPool::connect(&url).await.unwrap();
    let stub = LlmStub::start().await;
    let e = env(&stub, &[]);
    let mut a = active(&url, &e);
    let mut b = active(&url, &e);
    let b_id = ready(&pool, &mut b).await;
    let (adapter_a, turn, a_id, _) = start_turn(&pool, &mut a, &stub, "chan-z").await;
    let lease = lease_epoch(&pool, turn).await;

    a.sigstop();
    let hb = until("B takes the frozen owner's turn over", || async {
        let (_, _, _, owner, _, resumes) = the_turn(&pool).await?;
        ((owner, resumes) == (b_id, 1)).then_some(())?;
        Some((heartbeat(&pool, a_id).await, epoch_now(&pool).await))
    })
    .await;
    let ((not_stopped, age), now) = hb;
    assert!(now < lease, "the old lease had lapsed: {now} >= {lease}");
    assert!(not_stopped, "A's row was stopped");
    assert!(age >= 15.0, "A's heartbeat had not aged: {age}s");
    until("B completes the resumed turn", || async {
        let (_, s, r, o, x, n) = the_turn(&pool).await?;
        ((s.as_str(), r.as_deref(), o, x, n) == ("ended", Some("completed"), b_id, 1, 1))
            .then_some(())
    })
    .await;

    stub.release_first();
    a.sigcont();
    until("A counts the execution as fenced", || async {
        (a.metric(FENCED) == Some(1.0)).then_some(())
    })
    .await;
    assert_eq!(completed(&b).await, 1.0, "{}", logs(&a, &b));
    assert_eq!(a.metric(COMPLETED).unwrap_or(0.0), 0.0, "{}", logs(&a, &b));
    // The adapter is attached to A, and an End is delivered by the replica holding the instance's current session: B's End of the
    // resumed turn is stored and reaches it once A is alive again, exactly once, and the fenced A sent none of its own.
    until("B's End reaches the adapter attached to A", || async {
        (!adapter_a.ends.lock().unwrap().is_empty()).then_some(())
    })
    .await;
    assert_eq!(*adapter_a.ends.lock().unwrap(), vec![turn.to_string()]);
    // A negative check, so it needs a window: nothing more arrives (the drain would have sent a duplicate within a poll or two).
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    assert_eq!(
        *adapter_a.ends.lock().unwrap(),
        vec![turn.to_string()],
        "still exactly one End"
    );
    let (_, s, r, o, x, n) = the_turn(&pool).await.unwrap();
    assert_eq!(
        (s.as_str(), r.as_deref(), o, x, n),
        ("ended", Some("completed"), b_id, 1, 1)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_older_replica_leaves_resumable_rows_to_the_newer_ready_peer() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = PgPool::connect(&url).await.unwrap();
    let stub = LlmStub::start().await;
    stub.release_first();
    let mut n = active(&url, &env(&stub, &[]));
    let n_id = ready(&pool, &mut n).await;
    let mut o = active(
        &url,
        &env(&stub, &[("KUBECLAW_UNSTABLE_BINARY_VERSION", "0.0.1")]),
    );
    let o_id = ready(&pool, &mut o).await;
    until("O's gate line", || async {
        o.log().contains(GATE_LINE).then_some(())
    })
    .await;

    let o_base = o.metric(TURN_RECOVERY_OK).unwrap_or(0.0);
    let user = insert_instance_and_user(&pool, "chan-g").await;
    let mut ids = Vec::new();
    for i in 0..6 {
        ids.push(seed_resumable(&pool, "chan-g", &format!("conv-{i}"), user).await);
    }
    sqlx::query("UPDATE turn SET lease_until = now() - interval '10 seconds'")
        .execute(&pool)
        .await
        .unwrap();

    until("N takes all six rows", || async {
        let owned: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM turn WHERE owner_instance = $1 AND state = 'ended' AND end_reason = 'completed'",
        )
        .bind(n_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        (owned == 6).then_some(())
    })
    .await;
    // O keeps running its recovery passes while the rows are N's: it left them alone, and none is O's.
    until("O completes three more recovery passes", || async {
        (o.metric(TURN_RECOVERY_OK).unwrap_or(0.0) >= o_base + 3.0).then_some(())
    })
    .await;
    let (mine, total): (i64, i64) =
        sqlx::query_as("SELECT count(*) FILTER (WHERE owner_instance = $1), count(*) FROM turn")
            .bind(o_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((mine, total), (0, ids.len() as i64), "{}", logs(&n, &o));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_single_mode_restart_resumes_a_killed_processs_turn_in_its_startup_pass() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = PgPool::connect(&url).await.unwrap();
    let stub = LlmStub::start().await;
    let mut a = single(&url, &stub);
    a.wait_ready(START);
    insert_instance_and_user(&pool, "chan-s").await;
    let adapter_a = connect(&a.grpc, "chan-s").await;
    send_inbound(&adapter_a, "conv-1", "k-1").await;
    stub.wait_calls(1).await;
    let (turn, _, _, old_owner, _, _) =
        until("the running turn row", || async { the_turn(&pool).await }).await;

    a.kill9();
    // Single mode registers an instance row too. Refreshing the dead process's heartbeat makes its row read alive (not stopped, beat
    // younger than 15 s) for the next 15 s whatever its last beat was, so only the lock probe `serve` wires into the restart's STARTUP
    // pass can explain a takeover while the row says alive.
    sqlx::query("UPDATE coordinator_instance SET last_seen_at = now() WHERE id = $1")
        .bind(old_owner)
        .execute(&pool)
        .await
        .unwrap();
    let mut a2 = single(&url, &stub);
    let adapter = {
        a2.wait_ready(START);
        connect(&a2.grpc, "chan-s").await
    };
    let hb = until("the restarted process takes the turn over", || async {
        let (_, _, _, owner, _, _) = the_turn(&pool).await?;
        (owner != old_owner).then_some(())?;
        let hb = sqlx::query_as::<_, (bool, f64)>(
            "SELECT stopped_at IS NULL, extract(epoch from now() - last_seen_at)::float8 FROM coordinator_instance WHERE id = $1",
        )
        .bind(old_owner)
        .fetch_optional(&pool)
        .await
        .unwrap();
        Some(hb)
    })
    .await;
    let (not_stopped, age) = hb.expect("the old owner's instance row exists");
    assert!(not_stopped, "the old owner's row was stopped");
    assert!(age < 15.0, "the old owner's heartbeat had aged: {age}s");
    until("the restarted process completes the turn", || async {
        let (_, s, r, _, x, n) = the_turn(&pool).await?;
        ((s.as_str(), r.as_deref(), x, n) == ("ended", Some("completed"), 1, 1)).then_some(())
    })
    .await;
    assert_eq!(stub.calls(), 2);
    until("the adapter's End", || async {
        (!adapter.ends.lock().unwrap().is_empty()).then_some(())
    })
    .await;
    assert_eq!(*adapter.ends.lock().unwrap(), vec![turn.to_string()]);
}

//! The drain primitives (HA R11 Task 4, HA-D22): admission ordering against the drain flag, `/readyz`, waiting for running turns, session
//! closing by instance, and the attach refusal. One database, replicas as `Node`s; the model holds every call until released. Races are
//! forced with the admission pause hook, never timed.

mod common;
#[path = "common/slot_world.rs"]
mod slot_world;

use std::collections::HashSet;
use std::time::Duration;

use axum::body::Body;
use axum::http::Request;
use kubeclaw_coordinator::readiness::Readiness;
use kubeclaw_coordinator::server::drain::{run_with, DrainReport, Targets, POST_WINDOW_CAP};
use slot_world::{until, Node, World, ALICE_NATIVE, BOB_NATIVE};
use tower::ServiceExt;

const ROOM: &str = "room";

fn targets<'a>(w: &'a World, n: &'a Node, readiness: &'a Readiness) -> Targets<'a> {
    Targets {
        pool: &w.pool,
        control: &n.control,
        registry: &n.registry,
        outbound: None,
        readiness,
        replica: None,
        me: Some(n.id),
    }
}

/// Asserts, without any wall-clock wait, that the drain is past marking itself draining and still has not returned.
async fn still_pending<F>(run: &mut F, readiness: &Readiness)
where
    F: std::future::Future<Output = DrainReport> + Unpin,
{
    tokio::select! {
        report = &mut *run => panic!("the drain returned while a turn runs: {report:?}"),
        () = until("the drain marks readiness draining", || async { readiness.is_draining() }) => {}
    }
    assert!(
        futures::poll!(&mut *run).is_pending(),
        "the drain must wait for the running turn"
    );
}

async fn queued_admitters(w: &World) -> Vec<Option<uuid::Uuid>> {
    sqlx::query_scalar(
        "SELECT admitted_by FROM turn WHERE conversation_ref = $1 AND state = 'queued'",
    )
    .bind(ROOM)
    .fetch_all(&w.pool)
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn an_admission_straddling_begin_drain_never_leaves_admitted_by_me() {
    let w = World::new().await;
    let n = w.node(true).await;
    // Alice's turn is held in the model for the whole test, so the drain has a reason to stay open for its 60 s window.
    n.say(ALICE_NATIVE, ROOM, "k1", "first").await;
    w.llm.wait_started(1).await;
    let (reached, release) = n.control.pause_admission_before_commit();
    n.send(Node::inbound(BOB_NATIVE, ROOM, "k2", "second"))
        .await;
    tokio::time::timeout(Duration::from_secs(60), reached.notified())
        .await
        .expect("the admission never reached its pause point");
    let readiness = Readiness::new(Duration::from_secs(3));
    let t = targets(&w, &n, &readiness);
    let draining = run_with(&t, Duration::from_secs(60));
    tokio::pin!(draining);
    let steps = async {
        // The drain parks at `admissions_settled`: the flag is set, its first clear is done and the admission is still uncommitted.
        n.control.admissions_settle_parked().await;
        assert!(n.control.is_draining());
        assert!(
            queued_admitters(&w).await.is_empty(),
            "nothing is committed yet"
        );
        release.notify_one();
        // The admission commits `admitted_by = me`; only the clear after `admissions_settled` can null it while the turn still runs.
        until("the straddling admission is cleared", || async {
            queued_admitters(&w).await == vec![None]
        })
        .await;
    };
    tokio::select! {
        report = &mut draining => panic!("the drain finished while Alice's turn runs: {report:?}"),
        () = steps => {}
    }
    assert_eq!(n.control.counts().running, 1, "Alice's turn still runs");
    w.llm.release(8);
    let report = tokio::time::timeout(Duration::from_secs(30), draining)
        .await
        .expect("the drain ends with the turn");
    assert!(report.cleared >= 1, "{report:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_admission_after_the_flag_is_stored_without_an_admitter() {
    let w = World::new().await;
    let n = w.node(true).await;
    n.say(ALICE_NATIVE, ROOM, "k1", "first").await;
    n.control.begin_drain();
    n.send(Node::inbound(BOB_NATIVE, ROOM, "k2", "second"))
        .await;
    until("the second message is stored queued", || async {
        queued_admitters(&w).await.len() == 1
    })
    .await;
    assert_eq!(queued_admitters(&w).await, vec![None]);
    w.llm.release(8);
}

#[tokio::test(flavor = "multi_thread")]
async fn drain_run_marks_draining_and_answers_readyz_503() {
    let w = World::new().await;
    let n = w.node(true).await;
    let readiness = Readiness::new(Duration::from_secs(3));
    readiness.record_success(std::time::Instant::now());
    let app = kubeclaw_coordinator::net::readyz_router(readiness.clone());
    let get = |app: axum::Router| async move {
        let res = app
            .oneshot(Request::get("/readyz").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = res.status().as_u16();
        let body = axum::body::to_bytes(res.into_body(), 1024).await.unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    };
    assert_eq!(get(app.clone()).await, (200, "ok".to_string()));
    let t = targets(&w, &n, &readiness);
    run_with(&t, Duration::ZERO).await;
    assert!(n.control.is_draining() && readiness.is_draining());
    assert_eq!(get(app).await, (503, "draining".to_string()));
}

#[tokio::test(flavor = "multi_thread")]
async fn drain_waits_for_a_running_turn_and_returns_when_it_ends() {
    let w = World::new().await;
    let n = w.node(true).await;
    n.say(ALICE_NATIVE, ROOM, "k1", "first").await;
    w.llm.wait_started(1).await;
    let readiness = Readiness::new(Duration::from_secs(3));
    let t = targets(&w, &n, &readiness);
    let run = run_with(&t, Duration::from_secs(60));
    tokio::pin!(run);
    still_pending(&mut run, &readiness).await;
    w.llm.release(8);
    let report: DrainReport = tokio::time::timeout(Duration::from_secs(30), run)
        .await
        .expect("the drain ends with the turn");
    assert_eq!(report.running_left, 0, "{report:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn drain_returns_at_the_window_with_turns_still_running() {
    let w = World::new().await;
    let n = w.node(true).await;
    n.say(ALICE_NATIVE, ROOM, "k1", "first").await;
    w.llm.wait_started(1).await;
    let readiness = Readiness::new(Duration::from_secs(3));
    let t = targets(&w, &n, &readiness);
    let report = run_with(&t, Duration::from_millis(400)).await;
    assert_eq!(report.running_left, 1, "{report:?}");
    assert!(report.waited >= Duration::from_millis(400), "{report:?}");
    w.llm.release(8);
}

#[tokio::test(flavor = "multi_thread")]
async fn drain_closes_idle_instances_sessions_at_once_and_busy_ones_when_their_turn_ends() {
    let w = World::new().await;
    let busy = w.node(true).await;
    let idle = w.node(true).await;
    busy.say(ALICE_NATIVE, ROOM, "k1", "first").await;
    w.llm.wait_started(1).await;
    let readiness = Readiness::new(Duration::from_secs(3));
    let sessions = |n: &Node| n.registry.session_ids(n.instance()).len();
    assert_eq!((sessions(&busy), sessions(&idle)), (1, 1));
    // The idle replica has no running turn: its session closes during the drain, which returns at once.
    let report = run_with(&targets(&w, &idle, &readiness), Duration::from_secs(60)).await;
    assert_eq!(
        (report.closed_sessions, sessions(&idle)),
        (1, 0),
        "{report:?}"
    );
    // The busy replica keeps its session while its turn runs and closes it when the turn ends.
    let busy_readiness = Readiness::new(Duration::from_secs(3));
    let t = targets(&w, &busy, &busy_readiness);
    let run = run_with(&t, Duration::from_secs(60));
    tokio::pin!(run);
    still_pending(&mut run, &busy_readiness).await;
    assert_eq!(sessions(&busy), 1, "a busy instance's session stays open");
    assert_eq!(
        busy.control.running_instances(),
        HashSet::from([busy.instance().to_string()])
    );
    w.llm.release(8);
    let report = tokio::time::timeout(Duration::from_secs(30), run)
        .await
        .unwrap();
    assert_eq!((report.running_left, sessions(&busy)), (0, 0), "{report:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_opened_while_draining_is_refused_unavailable() {
    let w = World::new().await;
    let n = w.node(true).await;
    assert!(
        n.open_session().await.is_ok(),
        "a session opens before the drain"
    );
    n.control.begin_drain();
    let Err(err) = n.open_session().await else {
        panic!("a session must be refused while draining")
    };
    assert_eq!(err.code(), tonic::Code::Unavailable, "{err:?}");
    assert_eq!(err.message(), "draining");
}

#[tokio::test(flavor = "multi_thread")]
async fn closing_sessions_leaves_the_pool_untouched() {
    let w = World::new().await;
    let n = w.node(true).await;
    let gauge = |pool: &sqlx::PgPool| {
        let mut out = String::new();
        kubeclaw_coordinator::db_metrics::render_for(pool, &mut out);
        out.lines()
            .find_map(|l| l.strip_prefix("kubeclaw_db_pool_in_use_connections "))
            .map(|v| v.trim().parse::<f64>().unwrap())
            .unwrap()
    };
    until("the session attaches", || async {
        n.registry.session_ids(n.instance()).len() == 1
    })
    .await;
    let before = gauge(&w.pool);
    let closed = n
        .registry
        .close_sessions_except(&HashSet::new(), "draining")
        .await;
    assert_eq!(closed, 1);
    assert_eq!(gauge(&w.pool), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_held_admission_does_not_hold_the_drain_past_its_cap() {
    // HA R11 fix wave I3: an admission that never finishes (parked before its commit) bounds the wait for admissions.
    let w = World::new().await;
    let n = w.node(true).await;
    let (reached, release) = n.control.pause_admission_before_commit();
    n.send(Node::inbound(BOB_NATIVE, ROOM, "k2", "second"))
        .await;
    tokio::time::timeout(Duration::from_secs(60), reached.notified())
        .await
        .expect("the admission never reached its pause point");
    let readiness = Readiness::new(Duration::from_secs(3));
    let t = targets(&w, &n, &readiness);
    let window = Duration::from_secs(1);
    let report = tokio::time::timeout(Duration::from_secs(60), run_with(&t, window))
        .await
        .expect("the drain returns while an admission is held");
    assert!(
        report.waited <= window + POST_WINDOW_CAP + Duration::from_secs(1),
        "{report:?}"
    );
    release.notify_one();
    w.llm.release(8);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_locked_queued_row_does_not_hold_the_drain_past_its_cap() {
    // HA R11 fix wave I3: every `admitted_by` clear blocks on a row lock another session holds; each is bounded and the whole drain
    // returns within its window plus the post-window cap.
    let w = World::new().await;
    let n = w.node(true).await;
    n.say(ALICE_NATIVE, ROOM, "k1", "first").await;
    w.llm.wait_started(1).await;
    n.send(Node::inbound(BOB_NATIVE, ROOM, "k2", "second"))
        .await;
    until("the second message is queued behind the first", || async {
        queued_admitters(&w).await == vec![Some(n.id)]
    })
    .await;
    let mut locker = w.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM turn WHERE conversation_ref = $1 AND state = 'queued' FOR UPDATE")
        .bind(ROOM)
        .execute(&mut *locker)
        .await
        .unwrap();
    let readiness = Readiness::new(Duration::from_secs(3));
    let t = targets(&w, &n, &readiness);
    let window = Duration::from_secs(1);
    let report = tokio::time::timeout(Duration::from_secs(60), run_with(&t, window))
        .await
        .expect("the drain returns while its clears are blocked");
    assert!(
        report.waited <= window + POST_WINDOW_CAP + Duration::from_secs(1),
        "{report:?}"
    );
    assert_eq!(report.running_left, 1, "{report:?}");
    locker.rollback().await.unwrap();
    w.llm.release(8);
}

/// A registered active replica row on `w`'s database (its loops are not started: nothing else writes its row).
async fn active_replica(w: &World) -> kubeclaw_coordinator::replica::Replica {
    use kubeclaw_coordinator::config::{CoordinatorConfig, CoordinatorMode};
    let url = w.url.clone();
    let config = CoordinatorConfig::from_lookup(&move |k| match k {
        "KUBECLAW_DATABASE_URL" => Some(url.clone().into()),
        "KUBECLAW_NAMESPACE" => Some("kubeclaw".into()),
        "KUBECLAW_KEYRING_PATH" => Some("/nonexistent/keyring".into()),
        "KUBECLAW_RESTRICTED_DNS_IP" => Some("10.0.0.1".into()),
        "KUBECLAW_WORKSPACE_INIT_IMAGE" => Some("img".into()),
        "KUBECLAW_BROKER_ANTHROPIC_BASE_URL" => Some("http://127.0.0.1:1/anthropic".into()),
        "KUBECLAW_CATALOG_PATH" => Some("/nonexistent/catalog".into()),
        _ => None,
    })
    .unwrap();
    let id = uuid::Uuid::new_v4();
    let session = kubeclaw_coordinator::replica::open_instance_session(&w.url, id)
        .await
        .unwrap()
        .open_leader(&w.url)
        .await
        .unwrap();
    let held = session.take().await.unwrap();
    kubeclaw_coordinator::replica::Replica::register(
        &w.pool,
        held,
        &config,
        CoordinatorMode::Active,
    )
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_draining_row_write_is_tried_once_more_after_the_admissions_settle() {
    // HA R11 fix wave M2: the first `begin_drain` times out on a held row lock; the retry after `admissions_settled` lands.
    let w = World::new().await;
    let n = w.node(true).await;
    let replica = active_replica(&w).await;
    let (reached, release) = n.control.pause_admission_before_commit();
    n.send(Node::inbound(BOB_NATIVE, ROOM, "k2", "second"))
        .await;
    tokio::time::timeout(Duration::from_secs(60), reached.notified())
        .await
        .expect("the admission never reached its pause point");
    let mut locker = w.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM coordinator_instance WHERE id = $1 FOR UPDATE")
        .bind(replica.id())
        .execute(&mut *locker)
        .await
        .unwrap();
    let readiness = Readiness::new(Duration::from_secs(3));
    let t = Targets {
        replica: Some(&replica),
        ..targets(&w, &n, &readiness)
    };
    let draining = run_with(&t, Duration::from_secs(1));
    tokio::pin!(draining);
    let steps = async {
        // The drain parks at `admissions_settled` only after its first row write has given up.
        n.control.admissions_settle_parked().await;
        locker.rollback().await.unwrap();
        release.notify_one();
    };
    tokio::select! {
        report = &mut draining => panic!("the drain returned before the admission settled: {report:?}"),
        () = steps => {}
    }
    tokio::time::timeout(Duration::from_secs(60), draining)
        .await
        .expect("the drain returns");
    let draining_since: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("SELECT draining_since FROM coordinator_instance WHERE id = $1")
            .bind(replica.id())
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert!(draining_since.is_some(), "the retried row write landed");
    w.llm.release(8);
}

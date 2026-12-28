//! Session presence (HA R9 Task 2): which replica holds which adapter session, which session of an instance is current (the alive row
//! with the highest `attach_seq`; nothing is ever closed because a newer session exists), and the instance-row prune behind the leader.
//! The loop counters are process-global, so tests that read them take `SERIAL`.
mod common;
#[path = "common/outbound_world.rs"]
mod outbound_world;

use std::time::Duration;

use kubeclaw_coordinator::channel::presence::{features_json, features_of};
use kubeclaw_coordinator::leader::LeaderGate;
use kubeclaw_coordinator::replica_prune;
use kubeclaw_coordinator::supervise;
use kubeclaw_proto::channel::{Features, ReplyMode, ThinkingLevel, ToolActivityLevel};
use kubeclaw_store::channel_session::{current, exists, register, NewSession};
use kubeclaw_store::coordinator_instance::prune_old;
use outbound_world::{make_dead, until, world, HASH};
use serde_json::json;
use uuid::Uuid;

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const POLL: Duration = Duration::from_millis(500);

fn every_field() -> Features {
    Features {
        streaming: true,
        attachments: true,
        threads: true,
        reactions: true,
        max_message_bytes: 4096,
        consulted_links: true,
        redaction: true,
        presence: true,
        acks: true,
        tool_events: true,
        retractions: true,
        approvals: true,
        reply_mode: ReplyMode::Summary as i32,
        tool_activity: ToolActivityLevel::ToolActivityDetail as i32,
        thinking: ThinkingLevel::ThinkingStream as i32,
        roster: true,
    }
}

fn acks() -> Features {
    Features {
        acks: true,
        ..Features::default()
    }
}

#[tokio::test]
async fn register_writes_a_row_with_features_and_unregister_removes_it() {
    let w = world(1, POLL).await;
    let r = &w.replicas[0];
    let a = r.attach("c1", every_field()).await;
    let row = r
        .presence
        .uuid_of(a.local)
        .expect("the local id maps to a row");
    let cur = current(&w.pool, "c1").await.unwrap().unwrap();
    assert_eq!((cur.session_id, cur.instance), (row, r.id));
    assert_eq!(cur.features, features_json(&every_field()));
    assert_eq!(cur.features["acks"], json!(true));
    assert_eq!(cur.features["approvals"], json!(true));
    r.presence.unregister(a.local);
    assert!(r.presence.uuid_of(a.local).is_none());
    until("the row to go", || async {
        !exists(&w.pool, row).await.unwrap()
    })
    .await;
}

#[test]
fn features_round_trip_covers_every_field() {
    let f = every_field();
    assert_eq!(features_of(&features_json(&f)), Some(f));
    assert_eq!(
        features_of(&features_json(&Features::default())),
        Some(Features::default())
    );
    assert_eq!(features_of(&json!({"acks": true})), None, "no proto_hex");
    assert_eq!(features_of(&json!({"proto_hex": "zz"})), None, "not hex");
}

#[tokio::test]
async fn a_failed_register_refuses_the_session_and_leaves_no_attached_session() {
    let w = world(1, POLL).await;
    // A fresh registry whose presence names a replica that has no row: the credential re-check passes and the insert fails (a foreign key).
    let registry = std::sync::Arc::new(kubeclaw_coordinator::ConnectionRegistry::new());
    registry.set_presence(
        kubeclaw_coordinator::channel::presence::SessionPresence::new(
            w.pool.clone(),
            uuid::Uuid::new_v4(),
        ),
    );
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    let out = kubeclaw_coordinator::channel::presence::attach_registered(
        &registry,
        &tx,
        "c1",
        acks(),
        HASH,
    )
    .await;
    assert!(out.is_none());
    let status = rx.recv().await.unwrap().unwrap_err();
    assert_eq!(status.code(), tonic::Code::Unavailable);
    assert_eq!(registry.live_session_count("c1"), 0);
}

#[tokio::test]
async fn the_current_session_moves_to_the_newer_attach_on_kc_session_and_the_older_stays_attached()
{
    let w = world(2, POLL).await;
    let (ra, rb) = (&w.replicas[0], &w.replicas[1]);
    let mut changes = ra.watch.subscribe_current();
    let a = ra.attach("c1", acks()).await;
    until("A to be current", || async {
        ra.presence.current_local(&ra.registry, "c1").await == Some(a.local)
    })
    .await;
    // A's watch announces the instance for the drain hook, once per transition (Some, then None).
    let announced = tokio::time::timeout(outbound_world::WITHIN, changes.recv()).await;
    assert_eq!(announced.unwrap().unwrap(), "c1");
    let b = rb.attach("c1", acks()).await;
    until("B to be current and A not", || async {
        rb.presence.current_local(&rb.registry, "c1").await == Some(b.local)
            && ra
                .presence
                .current_local(&ra.registry, "c1")
                .await
                .is_none()
    })
    .await;
    let announced = tokio::time::timeout(outbound_world::WITHIN, changes.recv()).await;
    assert_eq!(announced.unwrap().unwrap(), "c1");
    assert_eq!(ra.registry.live_session_count("c1"), 1);
    assert!(!a.token.is_cancelled(), "the older session is not closed");
    assert_eq!(ra.watch.pass().await, 0);
    assert!(!a.token.is_cancelled());
}

#[tokio::test]
async fn a_newer_session_on_the_same_replica_closes_nothing() {
    let w = world(1, POLL).await;
    let r = &w.replicas[0];
    let a = r.attach("c1", acks()).await;
    let b = r.attach("c1", acks()).await;
    until("the newer to be current", || async {
        r.presence.current_local(&r.registry, "c1").await == Some(b.local)
    })
    .await;
    assert_eq!(r.registry.session_ids("c1"), vec![a.local, b.local]);
    assert_eq!(r.registry.current_session_id("c1"), Some(b.local));
    assert!(!a.token.is_cancelled() && !b.token.is_cancelled());
    assert_eq!(r.watch.pass().await, 0);
}

#[tokio::test]
async fn a_newer_session_of_a_dead_replica_is_never_current() {
    let w = world(2, POLL).await;
    let (ra, rb) = (&w.replicas[0], &w.replicas[1]);
    let a = ra.attach("c1", acks()).await;
    let _b = rb.attach("c1", acks()).await;
    make_dead(&w.pool, rb.id).await;
    until("A to be current again", || async {
        ra.presence.current_local(&ra.registry, "c1").await == Some(a.local)
    })
    .await;
    assert!(rb
        .presence
        .current_local(&rb.registry, "c1")
        .await
        .is_none());
}

#[tokio::test]
async fn the_older_session_is_promoted_again_when_the_newer_replica_dies_and_the_adapter_reconnects(
) {
    let w = world(2, POLL).await;
    let (ra, rb) = (&w.replicas[0], &w.replicas[1]);
    let a = ra.attach("c1", acks()).await;
    let b = rb.attach("c1", acks()).await;
    until("B to be current", || async {
        rb.presence.current_local(&rb.registry, "c1").await == Some(b.local)
    })
    .await;
    // The watch announces a change of its view, and its background loop may not have run a pass since B attached (a loaded
    // runner can coalesce the passes), in which case it would see no change when B dies and announce nothing. A pass of our own
    // records the view with B's session newer than A's, so B's death is a change that must be announced.
    ra.watch.pass().await;
    let mut changes = ra.watch.subscribe_current();
    make_dead(&w.pool, rb.id).await;
    // The table moves current back to A's older session, and A's watch announces it without any new attach.
    until("A to be current by the table", || async {
        ra.presence.current_local(&ra.registry, "c1").await == Some(a.local)
    })
    .await;
    tokio::time::timeout(outbound_world::WITHIN, changes.recv())
        .await
        .unwrap()
        .unwrap();
    // The adapter reconnects to A: its new session is the highest attach_seq of an alive replica.
    let a2 = ra.attach("c1", acks()).await;
    until("the reconnect to be current", || async {
        ra.presence.current_local(&ra.registry, "c1").await == Some(a2.local)
    })
    .await;
    assert!(!a.token.is_cancelled());
}

#[tokio::test]
async fn a_session_whose_row_was_pruned_is_closed_by_its_own_replica() {
    let w = world(1, POLL).await;
    let r = &w.replicas[0];
    let a = r.attach("c1", acks()).await;
    let keep = r.attach("c2", acks()).await;
    let row = r.presence.uuid_of(a.local).unwrap();
    kubeclaw_store::channel_session::unregister(&w.pool, row)
        .await
        .unwrap();
    until("the session to be closed", || async {
        a.token.is_cancelled()
    })
    .await;
    assert_eq!(r.registry.live_session_count("c1"), 0);
    assert!(
        !keep.token.is_cancelled(),
        "only the session whose row is gone is closed"
    );
    assert!(r.presence.uuid_of(a.local).is_none());
}

#[tokio::test]
async fn a_lost_kc_session_notify_is_covered_by_the_poll() {
    let w = world(1, POLL).await;
    let r = &w.replicas[0];
    let a = r.attach("c1", acks()).await;
    let row = r.presence.uuid_of(a.local).unwrap();
    r.bus.drop_notifications(true);
    let started = tokio::time::Instant::now();
    kubeclaw_store::channel_session::unregister(&w.pool, row)
        .await
        .unwrap();
    until("the poll to close it", || async { a.token.is_cancelled() }).await;
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "closed by the poll, not much later: {:?}",
        started.elapsed()
    );
}

async fn stale_replica(pool: &sqlx::PgPool, hours: i64) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO coordinator_instance (id, pod_name, pod_ip, gateway_port, admin_port, grpc_port, tls, binary_version, schema_version, mode, started_at, last_seen_at) VALUES ($1, 'p', '10.0.0.9', 1, 2, 3, false, '0.1.0', 117, 'active', now() - make_interval(hours => $2::int + 1), now() - make_interval(hours => $2::int))")
        .bind(id)
        .bind(hours as i32)
        .execute(pool)
        .await
        .unwrap();
    id
}

async fn replica_rows(pool: &sqlx::PgPool, id: Uuid) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM coordinator_instance WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn session_row(pool: &sqlx::PgPool, instance: Uuid) {
    register(
        pool,
        &NewSession {
            session_id: Uuid::new_v4(),
            channel_instance_id: "c1",
            instance,
            features: json!({}),
            credential_hash: "h",
        },
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn the_prune_runs_only_on_the_leader_and_removes_session_rows_before_instance_rows() {
    let _s = SERIAL.lock().await;
    let w = world(1, POLL).await;
    let stale = stale_replica(&w.pool, 24 * 8).await;
    session_row(&w.pool, stale).await;
    // A promoted `follower()` gate has no leader session to verify, so the leader is `always()` (as in `leader_duties.rs`).
    let (leader, follower) = (LeaderGate::always(), LeaderGate::follower());
    let handle = supervise::register("replica_prune_test");
    replica_prune::pass(&w.pool, &follower, &handle).await;
    assert_eq!(
        replica_rows(&w.pool, stale).await,
        1,
        "a follower deletes nothing"
    );
    // The instance prune alone keeps a row that a session row still references.
    assert_eq!(prune_old(&w.pool, 168).await.unwrap(), 0);
    assert_eq!(replica_rows(&w.pool, stale).await, 1);
    replica_prune::pass(&w.pool, &leader, &handle).await;
    assert_eq!(
        replica_rows(&w.pool, stale).await,
        0,
        "session rows went first, then the instance row"
    );
    assert_eq!(
        replica_rows(&w.pool, w.replicas[0].id).await,
        1,
        "a live replica is untouched"
    );
    assert_eq!(
        replica_prune::prune_once(&w.pool).await.unwrap(),
        replica_prune::PruneCounts::default()
    );
}

#[tokio::test]
async fn single_mode_still_prunes_instance_rows() {
    let _s = SERIAL.lock().await;
    let w = world(1, POLL).await;
    let old = stale_replica(&w.pool, 24 * 8).await;
    let young = stale_replica(&w.pool, 24).await;
    let handle = supervise::register("replica_prune_single_test");
    replica_prune::pass(&w.pool, &LeaderGate::always(), &handle).await;
    assert_eq!(replica_rows(&w.pool, old).await, 0);
    assert_eq!(replica_rows(&w.pool, young).await, 1);
}

#[tokio::test]
async fn a_row_left_behind_by_a_failed_unregister_is_removed_by_the_next_pass() {
    let w = world(2, Duration::from_secs(3600)).await;
    let (ra, rb) = (&w.replicas[0], &w.replicas[1]);
    let a = ra.attach("c1", acks()).await;
    let b = rb.attach("c1", acks()).await;
    until("B to be current", || async {
        rb.presence.current_local(&rb.registry, "c1").await == Some(b.local)
    })
    .await;
    // B's loop is stopped (an in-flight pass finished), so no initial, resync or signal pass can run between the ghost and the test's pass.
    rb.watch.halt_for_test().await;
    // B's session ended but its delete never landed: forget the mapping, keep the row (a failed or never-run spawned delete).
    let ghost = rb.presence.uuid_of(b.local).unwrap();
    rb.presence.forget_for_test(b.local);
    assert!(exists(&w.pool, ghost).await.unwrap());
    assert_eq!(
        current(&w.pool, "c1").await.unwrap().unwrap().session_id,
        ghost
    );
    rb.watch.pass().await;
    assert!(
        !exists(&w.pool, ghost).await.unwrap(),
        "the pass removed the ghost row"
    );
    until("A to be current again", || async {
        ra.presence.current_local(&ra.registry, "c1").await == Some(a.local)
    })
    .await;
    assert!(
        exists(&w.pool, ra.presence.uuid_of(a.local).unwrap())
            .await
            .unwrap(),
        "live rows are kept"
    );
}

//! The approval event streams read the `approval_event` table (HA R8 Task 6): two admin servers (two "replicas") over one database and one
//! signal bus show the same events, in commit order, with the table's decimal ids; a resume works on either one, across a restart, and
//! the replay bound is retention. Races are forced with a held transaction, never with timing.

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{Duration as Dur, Utc};
use common::approvals_world::{seed_password, PASSWORD};
use common::delegated_http::{self as dh, Frame, Next, Sse};
use common::runs_world::{insert_run, park, set_status, RunKind};
use common::{http_login, insert_user};
use kubeclaw_broker::shutdown::{Shutdown, Trigger};
use kubeclaw_coordinator::signal_bus::SignalBus;
use kubeclaw_coordinator::turn::control::TurnControl;
use kubeclaw_store::access_grant::Scope;
use kubeclaw_store::approval_event;
use kubeclaw_store::approval_request::{self as ar, NewApproval};
use kubeclaw_test_support::fixtures::insert_channel;
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

const WITHIN: Duration = Duration::from_secs(20);
const RETENTION: Duration = Duration::from_secs(30 * 86400);
const OWNER_EVENTS: &str = "/v1/approval-events";
const DELEGATED_EVENTS: &str = "/v1/delegated/approval-events";

struct Rig {
    pool: PgPool,
    bus: Arc<SignalBus>,
    a: std::net::SocketAddr,
    b: std::net::SocketAddr,
    alice_a: String,
    alice_b: String,
    carol_a: String,
    poll: Duration,
    _trigger: Trigger,
    _g: kubeclaw_test_support::Guard,
}

/// A server over `pool` and `bus`: its own `TurnControl`, nothing shared with its sibling but the database and the bus.
async fn serve(pool: &PgPool, bus: &Arc<SignalBus>, poll: Duration) -> std::net::SocketAddr {
    let bus = bus.clone();
    common::spawn_admin_server_tuned(pool.clone(), Arc::new(TurnControl::default()), move |s| {
        s.with_signal_bus(bus, poll)
            .with_agent_run_api_enabled(true)
            .with_run_event_poll(Duration::from_secs(3600))
            .with_approval_keepalive(Duration::from_millis(200))
    })
    .await
}

async fn rig(poll: Duration) -> Rig {
    let (url, g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = g.connect(sqlx::postgres::PgPoolOptions::new()).await;
    insert_channel(&pool, "c1", "none").await;
    for name in ["alice", "bob", "carol"] {
        let user = insert_user(&pool, name).await;
        seed_password(&pool, user).await;
    }
    let (trigger, shutdown) = Shutdown::channel();
    let bus = SignalBus::new();
    bus.spawn(url, shutdown);
    let deadline = Instant::now() + WITHIN;
    while !bus.connected() {
        assert!(Instant::now() < deadline, "the bus never connected");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let (a, b) = (
        serve(&pool, &bus, poll).await,
        serve(&pool, &bus, poll).await,
    );
    Rig {
        alice_a: http_login(a, "alice", PASSWORD).await,
        alice_b: http_login(b, "alice", PASSWORD).await,
        carol_a: http_login(a, "carol", PASSWORD).await,
        pool,
        bus,
        a,
        b,
        poll,
        _trigger: trigger,
        _g: g,
    }
}

fn new_approval(principal: Uuid) -> NewApproval {
    NewApproval {
        id: Uuid::new_v4(),
        principal,
        turn_id: "t".into(),
        channel_instance: "c1".into(),
        conversation_ref: "room".into(),
        tool: "mail__send".into(),
        source: json!({"kind": "capability", "capability": "mail"}),
        reasons: json!([]),
        rewritten_by: None,
        arguments_sha256: "ab".repeat(32),
        rationale: None,
        expires_at: Utc::now() + Dur::minutes(5),
        required_resources: None,
        channel_code_hash: None,
        owner_subject: None,
    }
}

/// A pending approval of `owner` (its `created` event is written by the table's trigger).
async fn pending(pool: &PgPool, owner: &str) -> Uuid {
    let new = new_approval(dh::uid(pool, owner).await);
    ar::insert(pool, &new).await.unwrap();
    new.id
}

fn id_of(f: &Frame) -> i64 {
    f.id.as_deref()
        .unwrap_or_else(|| panic!("{} has no id", f.name))
        .parse()
        .unwrap_or_else(|_| panic!("{} id {:?} is not a decimal", f.name, f.id))
}

async fn open(addr: std::net::SocketAddr, token: &str, path: &str, last: Option<&str>) -> Sse {
    Sse::open_from(addr, token, path, last)
        .await
        .unwrap_or_else(|e| panic!("{path} refused: {e:?}"))
}

/// Backdates every event and resolved row, then prunes the way the pruner does.
async fn age_and_prune(pool: &PgPool, event_ids: &str) {
    sqlx::query(&format!(
        "UPDATE approval_event SET created_at = now() - interval '40 days' WHERE id IN ({event_ids})"
    ))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("UPDATE approval_request SET decided_at = now() - interval '40 days' WHERE state <> 'pending'")
        .execute(pool)
        .await
        .unwrap();
    ar::prune_resolved_older_than(pool, RETENTION)
        .await
        .unwrap();
    approval_event::prune_older_than(pool, RETENTION)
        .await
        .unwrap();
}

#[tokio::test]
async fn events_written_on_b_reach_a_stream_on_a_in_commit_order() {
    let r = rig(Duration::from_millis(100)).await;
    let mut sse = open(r.a, &r.alice_a, OWNER_EVENTS, None).await;
    assert_eq!(sse.next().await.name, "snapshot");
    // Written by "the other replica": straight into the table through the shared pool, a decision included.
    let first = pending(&r.pool, "alice").await;
    let second = pending(&r.pool, "alice").await;
    assert!(ar::resolve_row(&r.pool, first, "denied", "api")
        .await
        .unwrap());
    let frames = [sse.next().await, sse.next().await, sse.next().await];
    let names: Vec<_> = frames.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(
        names,
        ["approval.created", "approval.created", "approval.resolved"]
    );
    let ids: Vec<i64> = frames.iter().map(id_of).collect();
    assert!(ids.windows(2).all(|w| w[0] < w[1]), "commit order: {ids:?}");
    assert_eq!(frames[0].data["id"], first.to_string());
    assert_eq!(frames[1].data["id"], second.to_string());
    assert_eq!(
        (
            frames[2].data["status"].as_str(),
            frames[2].data["resolution"].as_str()
        ),
        (Some("denied"), Some("api"))
    );
    // The same events through the other server's stream.
    let mut on_b = open(r.b, &r.alice_b, OWNER_EVENTS, Some("0")).await;
    for f in &frames {
        let g = on_b.next().await;
        assert_eq!((&g.name, g.id.as_deref()), (&f.name, f.id.as_deref()));
    }
}

#[tokio::test]
async fn a_stream_resumes_on_the_other_listener_from_last_event_id_with_no_gap_and_no_reset() {
    let r = rig(Duration::from_millis(100)).await;
    let mut sse = open(r.a, &r.alice_a, OWNER_EVENTS, None).await;
    sse.next().await;
    for _ in 0..3 {
        pending(&r.pool, "alice").await;
    }
    let mut last = 0;
    for _ in 0..3 {
        last = id_of(&sse.next().await);
    }
    drop(sse);
    // Three events commit while the resume opens on B.
    let (pool, token, b) = (r.pool.clone(), r.alice_b.clone(), r.b);
    let writer = async {
        for _ in 0..3 {
            pending(&pool, "alice").await;
        }
    };
    let resume_at = last.to_string();
    let (mut on_b, ()) = tokio::join!(open(b, &token, OWNER_EVENTS, Some(&resume_at)), writer);
    for want in last + 1..=last + 3 {
        let f = on_b.next().await;
        assert_eq!(
            (f.name.as_str(), id_of(&f)),
            ("approval.created", want),
            "no reset, no gap, none repeated"
        );
    }
    assert!(
        matches!(
            on_b.poll_next(Duration::from_millis(400)).await,
            Next::Timeout
        ),
        "nothing repeated afterwards"
    );
}

#[tokio::test]
async fn a_resume_survives_a_restart_of_the_wiring() {
    let r = rig(Duration::from_millis(100)).await;
    let mut sse = open(r.a, &r.alice_a, OWNER_EVENTS, None).await;
    sse.next().await;
    pending(&r.pool, "alice").await;
    let seen = id_of(&sse.next().await);
    drop(sse);
    pending(&r.pool, "alice").await;
    // A new server over the same database: new state, new process token, nothing in memory.
    let restarted = serve(&r.pool, &r.bus, r.poll).await;
    let token = http_login(restarted, "alice", PASSWORD).await;
    let mut resumed = open(restarted, &token, OWNER_EVENTS, Some(&seen.to_string())).await;
    let f = resumed.next().await;
    assert_eq!(
        (f.name.as_str(), id_of(&f)),
        ("approval.created", seen + 1),
        "no `restart` reset"
    );
}

#[tokio::test]
async fn old_epoch_ids_reset_with_restart() {
    let r = rig(Duration::from_millis(100)).await;
    for path in [OWNER_EVENTS, DELEGATED_EVENTS] {
        let token = if path == OWNER_EVENTS {
            &r.alice_a
        } else {
            &r.carol_a
        };
        let mut sse = open(r.a, token, path, Some("0123456789abcdef-7")).await;
        let reset = sse.next().await;
        assert_eq!(
            (reset.name.as_str(), reset.data["reason"].as_str()),
            ("reset", Some("restart")),
            "{path}"
        );
        assert_eq!(sse.next().await.name, "snapshot", "{path}");
    }
}

#[tokio::test]
async fn junk_ids_reset_with_unknown_id_and_future_ids_with_unknown_id() {
    let r = rig(Duration::from_millis(100)).await;
    pending(&r.pool, "alice").await;
    for junk in ["garbage", "-5", "1-", "12345678901234567890", "999999999"] {
        let mut sse = open(r.a, &r.alice_a, OWNER_EVENTS, Some(junk)).await;
        let reset = sse.next().await;
        assert_eq!(
            (reset.name.as_str(), reset.data["reason"].as_str()),
            ("reset", Some("unknown_id")),
            "{junk}"
        );
        assert_eq!(sse.next().await.name, "snapshot", "{junk}");
    }
}

#[tokio::test]
async fn an_id_older_than_the_pruned_events_resets_with_expired_then_snapshots() {
    let r = rig(Duration::from_millis(100)).await;
    // Event 1: a request that stays pending (the pruner keeps its events however old). Events 2 and 3: a request resolved and pruned.
    let kept = pending(&r.pool, "alice").await;
    let done = pending(&r.pool, "alice").await;
    ar::resolve_row(&r.pool, done, "denied", "api")
        .await
        .unwrap();
    age_and_prune(&r.pool, "1, 2, 3").await;
    let head = approval_event::head(&r.pool).await.unwrap();
    assert_eq!(
        approval_event::bounds(&r.pool, RETENTION).await.unwrap(),
        None,
        "no event of the last 30 days yet"
    );
    let fresh = pending(&r.pool, "alice").await;
    // The oldest held id is 1 (the kept event), but the oldest WITHIN retention is 4: a client at 1 has missed 2 and 3.
    for stale in ["1", "2"] {
        let mut sse = open(r.a, &r.alice_a, OWNER_EVENTS, Some(stale)).await;
        let reset = sse.next().await;
        assert_eq!(
            (reset.name.as_str(), reset.data["reason"].as_str()),
            ("reset", Some("expired")),
            "after {stale}"
        );
        let snap = sse.next().await;
        assert_eq!(snap.name, "snapshot");
        let listed: Vec<_> = snap.data["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["id"].as_str().unwrap().to_string())
            .collect();
        assert!(
            listed.contains(&kept.to_string()) && listed.contains(&fresh.to_string()),
            "{listed:?}"
        );
    }
    // The newest pruned id's successor is held: resuming at the head of the pruned range replays.
    let mut ok = open(r.a, &r.alice_a, OWNER_EVENTS, Some(&head.to_string())).await;
    let f = ok.next().await;
    assert_eq!((f.name.as_str(), id_of(&f)), ("approval.created", head + 1));
}

#[tokio::test]
// Unforced part: an event created between the head read and the row read cannot be injected (no hook between the two reads); that case rests
// on `Reflected::snapshot_shows`. The forced lock test below covers the head being read under the event lock.
async fn the_snapshot_id_is_the_head_and_events_at_or_below_it_are_not_repeated() {
    let r = rig(Duration::from_millis(100)).await;
    let (x, y) = (
        pending(&r.pool, "alice").await,
        pending(&r.pool, "alice").await,
    );
    let head = approval_event::head(&r.pool).await.unwrap();
    let mut sse = open(r.a, &r.alice_a, OWNER_EVENTS, None).await;
    let snap = sse.next().await;
    assert_eq!(
        snap.id.as_deref(),
        Some(head.to_string().as_str()),
        "the snapshot id is the head"
    );
    let listed: Vec<_> = snap.data["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap().to_string())
        .collect();
    assert!(listed.contains(&x.to_string()) && listed.contains(&y.to_string()));
    // Events at or below the head are in the snapshot and never sent again; the next one is the head's successor.
    let z = pending(&r.pool, "alice").await;
    let f = sse.next().await;
    assert_eq!(
        (f.name.as_str(), id_of(&f), f.data["id"].as_str()),
        ("approval.created", head + 1, Some(z.to_string().as_str()))
    );
}

#[tokio::test]
async fn a_stream_lists_only_its_principals_events_and_a_delegate_sees_grantors_events_while_granted(
) {
    let r = rig(Duration::from_millis(100)).await;
    let grant = dh::grant(&r.pool, "carol", "alice", &[Scope::ApprovalsRead], "alice").await;
    let mut owner = open(r.a, &r.alice_a, OWNER_EVENTS, None).await;
    let mut delegate = open(
        r.b,
        &http_login(r.b, "carol", PASSWORD).await,
        DELEGATED_EVENTS,
        None,
    )
    .await;
    owner.next().await;
    delegate.next().await;
    let _bobs = pending(&r.pool, "bob").await;
    let alices = pending(&r.pool, "alice").await;
    for (who, sse) in [("owner", &mut owner), ("delegate", &mut delegate)] {
        let f = sse.next().await;
        assert_eq!(
            (f.name.as_str(), f.data["id"].as_str()),
            ("approval.created", Some(alices.to_string().as_str())),
            "{who}: bob's event is not shown"
        );
    }
    // Revoked: the delegate gets nothing more, the owner still does.
    dh::revoke(&r.pool, grant, "alice").await;
    pending(&r.pool, "alice").await;
    assert_eq!(owner.next().await.name, "approval.created");
    assert!(
        matches!(
            delegate.poll_next(Duration::from_millis(600)).await,
            Next::Timeout
        ),
        "no event after the grant ended"
    );
}

#[tokio::test]
async fn two_events_committed_while_a_stream_opens_are_delivered_once() {
    let r = rig(Duration::from_millis(100)).await;
    // T1 inserts two rows and fires its deferred event triggers (`IMMEDIATE`): it now holds the global event lock, uncommitted.
    let mut t1 = r.pool.begin().await.unwrap();
    let alice = dh::uid(&r.pool, "alice").await;
    let rows = [new_approval(alice), new_approval(alice)];
    for row in &rows {
        ar::insert_in(&mut t1, row, None, false, None)
            .await
            .unwrap();
    }
    sqlx::query("SET CONSTRAINTS ALL IMMEDIATE")
        .execute(&mut *t1)
        .await
        .unwrap();
    // The stream opens: its head read queues behind T1's lock. Once that is seen blocked, T1 commits.
    let (pool, addr, token) = (r.pool.clone(), r.a, r.alice_a.clone());
    let opener = open(addr, &token, OWNER_EVENTS, None);
    let release = async {
        let deadline = Instant::now() + WITHIN;
        loop {
            let blocked: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND NOT granted",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            if blocked > 0 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the opening stream never blocked on the event lock"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        t1.commit().await.unwrap();
    };
    let (mut sse, ()) = tokio::join!(opener, release);
    let snap = sse.next().await;
    assert_eq!(snap.name, "snapshot");
    assert_eq!(
        snap.data["items"].as_array().unwrap().len(),
        2,
        "both committed rows are in the snapshot"
    );
    assert_eq!(snap.id.as_deref(), Some("2"), "the head covers both events");
    // Neither event is delivered again: the next frame is the next event.
    let third = pending(&r.pool, "alice").await;
    let f = sse.next().await;
    assert_eq!(
        (f.name.as_str(), id_of(&f), f.data["id"].as_str()),
        ("approval.created", 3, Some(third.to_string().as_str()))
    );
}

#[tokio::test]
async fn a_stream_whose_credential_ends_closes_at_the_next_keepalive() {
    let r = rig(Duration::from_millis(100)).await;
    let mut sse = open(r.a, &r.alice_a, OWNER_EVENTS, None).await;
    sse.next().await;
    let status = reqwest::Client::new()
        .delete(format!("http://{}/v1/session", r.a))
        .bearer_auth(&r.alice_a)
        .send()
        .await
        .unwrap()
        .status();
    assert!(status.is_success(), "logout: {status}");
    loop {
        let f = sse.next().await;
        if f.name == "session_expired" {
            break;
        }
    }
    assert!(
        sse.closed_within(Duration::from_secs(30)).await,
        "closed after session_expired"
    );
}

#[tokio::test]
async fn run_streams_wake_on_a_decision_on_the_other_replica() {
    // The run stream's own poll is an hour: only the bus wake can deliver the decision in time.
    let r = rig(Duration::from_millis(100)).await;
    let run = insert_run(&r.pool, "alice", RunKind::Agent, None).await;
    let approval = park(&r.pool, run, "alice", "mail__send", "marker").await;
    let mut sse = open(
        r.a,
        &r.alice_a,
        &format!("/v1/agent-runs/{run}/events"),
        None,
    )
    .await;
    assert_eq!(sse.next().await.name, "snapshot");
    assert_eq!(sse.next().await.name, "approval.created");
    // The run's own write comes first (nothing signals it); the decision's commit is the only wake, and it finds the run changed.
    set_status(&r.pool, run, "running").await;
    assert!(ar::resolve_row(&r.pool, approval, "denied", "api")
        .await
        .unwrap());
    let mut names = Vec::new();
    while names.len() < 2 {
        names.push(sse.next().await.name);
    }
    names.sort();
    assert_eq!(names, ["approval.resolved", "run.updated"]);
}

#[tokio::test]
async fn the_events_of_recovery_erase_and_cancel_closed_rows_appear_on_the_stream() {
    let r = rig(Duration::from_millis(100)).await;
    let mut sse = open(r.a, &r.alice_a, OWNER_EVENTS, None).await;
    sse.next().await;
    let (cancelled, stale) = (
        pending(&r.pool, "alice").await,
        pending(&r.pool, "alice").await,
    );
    assert_eq!(ar::cancel_pending_for_turn(&r.pool, "t").await.unwrap(), 2);
    let swept = pending(&r.pool, "alice").await;
    sqlx::query("UPDATE approval_request SET expires_at = now() - interval '1 hour' WHERE id = $1")
        .bind(swept)
        .execute(&r.pool)
        .await
        .unwrap();
    assert_eq!(
        ar::cancel_pending_for_dead_owners(&r.pool, &[], Duration::from_secs(60))
            .await
            .unwrap(),
        1
    );
    let mut resolved = Vec::new();
    while resolved.len() < 3 {
        let f = sse.next().await;
        if f.name == "approval.resolved" {
            resolved.push((
                f.data["id"].as_str().unwrap().to_string(),
                f.data["status"].as_str().unwrap().to_string(),
                f.data["resolution"].as_str().unwrap().to_string(),
            ));
        }
    }
    for (id, resolution) in [
        (cancelled, "coordinator_restart"),
        (stale, "coordinator_restart"),
        (swept, "coordinator_restart"),
    ] {
        assert!(
            resolved
                .iter()
                .any(|r| r.0 == id.to_string() && r.1 == "cancelled" && r.2 == resolution),
            "{id}: {resolved:?}"
        );
    }
}

#[tokio::test]
async fn a_slow_consumer_is_served_from_the_table_and_never_sees_lagged() {
    let r = rig(Duration::from_millis(100)).await;
    let mut sse = open(r.a, &r.alice_a, OWNER_EVENTS, None).await;
    sse.next().await;
    // Far more events than any broadcast holds, while the client reads nothing.
    for _ in 0..700 {
        pending(&r.pool, "alice").await;
    }
    let mut last = 0;
    for n in 0..700 {
        let f = sse.next().await;
        assert_eq!(
            f.name, "approval.created",
            "frame {n}: never a reset or lagged"
        );
        assert!(id_of(&f) > last);
        last = id_of(&f);
    }
}

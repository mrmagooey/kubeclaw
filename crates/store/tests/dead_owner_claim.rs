//! Dead-owner recovery store queries (docs/specs/2026-12-11-v2-coordinator-ha.md HA-D3, HA-D5, HA-D6; HA R3 task 1).

use chrono::{Duration as Dur, Utc};
use kubeclaw_store::approval_request::{self as ar, NewApproval};
use kubeclaw_store::conversation::load_or_create_conversation;
use kubeclaw_store::coordinator_instance::{self as ci, NewInstance};
use kubeclaw_store::turn::*;
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use serde_json::json;
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

const LEASE: Duration = Duration::from_secs(60);

struct World {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    user: Uuid,
    conv: Uuid,
}

async fn world() -> World {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "c1", "none").await;
    let user = insert_user(&pool, "alice", None, "active").await;
    let conv = load_or_create_conversation(&pool, "c1", "room")
        .await
        .unwrap()
        .0;
    World {
        pool,
        _g: g,
        user,
        conv,
    }
}

/// A running turn row owned by `owner` whose lease is `lease_offset_secs` from now (negative: lapsed).
async fn running(w: &World, owner: Uuid, lease_offset_secs: i64) -> Uuid {
    let id = Uuid::new_v4();
    let t = NewTurn {
        id,
        kind: TurnKind::TaskResult,
        channel_instance_id: "c1".into(),
        // One running row per conversation key (migration 0114).
        conversation_ref: format!("room-{id}"),
        principal_id: w.user,
        conversation_id: Some(w.conv),
        source_ref: None,
        payload: None,
        owner,
        lease: LEASE,
        resume: None,
        admitted_by: None,
        owner_subject: None,
    };
    let mut conn = w.pool.acquire().await.unwrap();
    insert_running(&mut conn, &t).await.unwrap();
    set_lease(w, t.id, lease_offset_secs).await;
    // distinct, increasing created_at so ordering is deterministic
    t.id
}

async fn set_lease(w: &World, id: Uuid, off: i64) {
    sqlx::query("UPDATE turn SET lease_until = now() + make_interval(secs => $2) WHERE id = $1")
        .bind(id)
        .bind(off as f64)
        .execute(&w.pool)
        .await
        .unwrap();
}

async fn end_row(w: &World, id: Uuid, owner: Uuid) {
    end(
        &w.pool,
        &kubeclaw_store::fence::Fence::fresh(id, owner),
        EndReason::Completed,
    )
    .await
    .unwrap();
}

async fn queued(w: &World, owner: Uuid, lease_offset_secs: i64) -> Uuid {
    let id = running(w, owner, lease_offset_secs).await;
    sqlx::query("UPDATE turn SET state = 'queued' WHERE id = $1")
        .bind(id)
        .execute(&w.pool)
        .await
        .unwrap();
    id
}

async fn instance(w: &World, ready: bool) -> Uuid {
    let id = Uuid::new_v4();
    ci::register(
        &w.pool,
        &NewInstance {
            id,
            pod_name: "p".into(),
            pod_ip: "10.0.0.1".into(),
            gateway_port: 1,
            admin_port: 2,
            grpc_port: 3,
            tls: false,
            binary_version: "0.1.0".into(),
            schema_version: 110,
            mode: "active".into(),
        },
    )
    .await
    .unwrap();
    if ready {
        sqlx::query("UPDATE coordinator_instance SET ready_since = now() WHERE id = $1")
            .bind(id)
            .execute(&w.pool)
            .await
            .unwrap();
    }
    id
}

async fn seen_ago(w: &World, id: Uuid, secs: i64) {
    sqlx::query("UPDATE coordinator_instance SET last_seen_at = now() - make_interval(secs => $2) WHERE id = $1")
        .bind(id)
        .bind(secs as f64)
        .execute(&w.pool)
        .await
        .unwrap();
}

async fn claim(w: &World, scope: &ClaimScope<'_>, limit: i64, exclude: &[Uuid]) -> Vec<Uuid> {
    let mut tx = w.pool.begin().await.unwrap();
    let got = claim_recoverable_excluding(&mut tx, scope, limit, exclude)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    got.iter().map(|r| r.id).collect()
}

#[tokio::test]
async fn foreign_owners_lists_each_unfinished_owner_once_with_its_row_liveness() {
    let w = world().await;
    let me = Uuid::new_v4();
    let fresh = instance(&w, true).await;
    let stopped = instance(&w, true).await;
    ci::mark_stopped(&w.pool, stopped).await.unwrap();
    let old = instance(&w, true).await;
    seen_ago(&w, old, 16).await;
    let norow = Uuid::new_v4();
    let twice = instance(&w, true).await;
    let ended_only = Uuid::new_v4();
    for o in [fresh, stopped, old, norow, twice, twice, me] {
        running(&w, o, 60).await;
    }
    let e = running(&w, ended_only, 60).await;
    end_row(&w, e, ended_only).await;
    let mut got = foreign_owners(&w.pool, me).await.unwrap();
    got.sort_by_key(|f| f.owner);
    let mut want = vec![
        ForeignOwner {
            owner: fresh,
            row_alive: true,
            heartbeat_aged: false,
        },
        ForeignOwner {
            owner: stopped,
            row_alive: false,
            heartbeat_aged: false,
        },
        ForeignOwner {
            owner: old,
            row_alive: false,
            heartbeat_aged: true,
        },
        ForeignOwner {
            owner: norow,
            row_alive: false,
            heartbeat_aged: false,
        },
        ForeignOwner {
            owner: twice,
            row_alive: true,
            heartbeat_aged: false,
        },
    ];
    want.sort_by_key(|f| f.owner);
    assert_eq!(got, want);
}

#[tokio::test]
async fn claim_recoverable_takes_dead_owner_rows_whatever_their_lease_and_lapsed_rows_whatever_their_owner(
) {
    let w = world().await;
    let (me, dead, live) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let dead_fresh = running(&w, dead, 60).await;
    let live_fresh = running(&w, live, 60).await;
    let live_lapsed = running(&w, live, -5).await;
    let nil = running(&w, NIL_OWNER, -5).await;
    let own = running(&w, me, -5).await;
    let ended = running(&w, dead, -5).await;
    end_row(&w, ended, dead).await;
    let scope = ClaimScope {
        me,
        dead_owners: &[dead],
        hold_resumable: false,
        claimable_queued: None,
    };
    let got = claim(&w, &scope, 100, &[]).await;
    assert_eq!(got, vec![dead_fresh, live_lapsed, nil]);
    assert!(!got.contains(&live_fresh) && !got.contains(&own) && !got.contains(&ended));
}

#[tokio::test]
async fn claim_recoverable_orders_by_created_at_honours_exclude_and_skips_locked_rows() {
    let w = world().await;
    let (me, dead) = (Uuid::new_v4(), Uuid::new_v4());
    let ids = [
        running(&w, dead, 60).await,
        running(&w, dead, 60).await,
        running(&w, dead, 60).await,
    ];
    let scope = ClaimScope {
        me,
        dead_owners: &[dead],
        hold_resumable: false,
        claimable_queued: None,
    };
    assert_eq!(claim(&w, &scope, 100, &[]).await, ids.to_vec());
    assert_eq!(
        claim(&w, &scope, 100, &[ids[1]]).await,
        vec![ids[0], ids[2]]
    );
    assert_eq!(claim(&w, &scope, 1, &[]).await, vec![ids[0]]);
    let mut t1 = w.pool.begin().await.unwrap();
    let a = claim_recoverable_excluding(&mut t1, &scope, 2, &[])
        .await
        .unwrap();
    let mut t2 = w.pool.begin().await.unwrap();
    let b = claim_recoverable_excluding(&mut t2, &scope, 2, &[])
        .await
        .unwrap();
    assert_eq!(
        a.iter().map(|r| r.id).collect::<Vec<_>>(),
        vec![ids[0], ids[1]]
    );
    assert_eq!(b.iter().map(|r| r.id).collect::<Vec<_>>(), vec![ids[2]]);
    t1.rollback().await.unwrap();
    t2.rollback().await.unwrap();
}

#[tokio::test]
async fn the_version_hold_leaves_running_rows_unless_lapsed_more_than_60_seconds_and_never_holds_queued_rows(
) {
    let w = world().await;
    let (me, dead) = (Uuid::new_v4(), Uuid::new_v4());
    let _fresh = running(&w, dead, 60).await;
    let _lapsed30 = running(&w, dead, -30).await;
    let lapsed90 = running(&w, dead, -90).await;
    let q = queued(&w, dead, 60).await;
    let held = ClaimScope {
        me,
        dead_owners: &[dead],
        hold_resumable: true,
        claimable_queued: None,
    };
    assert_eq!(claim(&w, &held, 100, &[]).await, vec![lapsed90, q]);
    let open = ClaimScope {
        me,
        dead_owners: &[dead],
        hold_resumable: false,
        claimable_queued: None,
    };
    assert_eq!(claim(&w, &open, 100, &[]).await.len(), 4);
}

#[tokio::test]
async fn claim_lapsed_excluding_still_claims_only_lapsed_foreign_rows() {
    let w = world().await;
    let (me, other) = (Uuid::new_v4(), Uuid::new_v4());
    let lapsed = running(&w, other, -5).await;
    let skipped = running(&w, other, -5).await;
    running(&w, other, 60).await;
    running(&w, me, -5).await;
    let mut tx = w.pool.begin().await.unwrap();
    let got = claim_lapsed_excluding(&mut tx, me, 100, &[skipped])
        .await
        .unwrap();
    assert_eq!(got.iter().map(|r| r.id).collect::<Vec<_>>(), vec![lapsed]);
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn list_alive_peers_reports_ready_draining_and_age() {
    let w = world().await;
    let ready = instance(&w, true).await;
    let not_ready = instance(&w, false).await;
    let draining = instance(&w, true).await;
    sqlx::query("UPDATE coordinator_instance SET draining_since = now() WHERE id = $1")
        .bind(draining)
        .execute(&w.pool)
        .await
        .unwrap();
    let stopped = instance(&w, true).await;
    ci::mark_stopped(&w.pool, stopped).await.unwrap();
    let old = instance(&w, true).await;
    seen_ago(&w, old, 16).await;
    sqlx::query(
        "UPDATE coordinator_instance SET started_at = now() - interval '100 seconds' WHERE id = $1",
    )
    .bind(ready)
    .execute(&w.pool)
    .await
    .unwrap();
    let got = ci::list_alive_peers(&w.pool).await.unwrap();
    let by = |id: Uuid| got.iter().find(|p| p.id == id);
    assert_eq!(got.len(), 3);
    let r = by(ready).unwrap();
    assert!(
        r.ready && r.started_age_secs >= 100.0 && r.started_age_secs < 130.0,
        "{r:?}"
    );
    assert_eq!(
        (r.schema_version, r.binary_version.as_str()),
        (110, "0.1.0")
    );
    assert!(!by(not_ready).unwrap().ready);
    assert!(!by(draining).unwrap().ready);
    assert!(by(stopped).is_none() && by(old).is_none());
}

async fn pending(
    w: &World,
    turn: &str,
    run: Option<Uuid>,
    parked: bool,
    expires_in_secs: i64,
) -> Uuid {
    let id = Uuid::new_v4();
    ar::insert(
        &w.pool,
        &NewApproval {
            id,
            principal: w.user,
            turn_id: turn.into(),
            channel_instance: "c1".into(),
            conversation_ref: "room".into(),
            tool: "mail__send".into(),
            source: json!({"kind": "capability", "capability": "mail"}),
            reasons: json!([{"kind": "approval_tools"}]),
            rewritten_by: None,
            arguments_sha256: "ab".repeat(32),
            rationale: None,
            expires_at: Utc::now() + Dur::minutes(5),
            required_resources: None,
            channel_code_hash: None,
            owner_subject: None,
        },
    )
    .await
    .unwrap();
    sqlx::query("UPDATE approval_request SET parked = $2, agent_run_id = $3, expires_at = now() + make_interval(secs => $4) WHERE id = $1")
        .bind(id)
        .bind(parked)
        .bind(run)
        .bind(expires_in_secs as f64)
        .execute(&w.pool)
        .await
        .unwrap();
    id
}

async fn state_of(w: &World, id: Uuid) -> (String, Option<String>) {
    sqlx::query_as("SELECT state, resolution FROM approval_request WHERE id = $1")
        .bind(id)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn cancel_pending_for_dead_owners_cancels_by_turn_owner_run_owner_and_stale_expiry_only() {
    let w = world().await;
    let (dead, live) = (Uuid::new_v4(), Uuid::new_v4());
    let dead_turn = running(&w, dead, 60).await;
    let live_turn = running(&w, live, 60).await;
    let mk_run = |owner: Uuid| {
        let w = &w;
        async move {
            let id = Uuid::new_v4();
            sqlx::query(
                "INSERT INTO agent_run (id, profile, mode, principal, conversation_id, channel_instance_id, conversation_ref, \
                    parent_turn_id, parent_tool_use_id, status, profile_snapshot, effective_tools, task_text, owner_instance) \
                 VALUES ($1, 'general', 'foreground', $2, $3, 'c1', 'room', $4, 'u', 'running', '{}', '[]', '', $5)",
            )
            .bind(id).bind(w.user).bind(w.conv).bind(Uuid::new_v4().to_string()).bind(owner)
            .execute(&w.pool).await.unwrap();
            id
        }
    };
    let dead_run = mk_run(dead).await;
    let live_run = mk_run(live).await;
    let by_turn = pending(&w, &dead_turn.to_string(), None, false, 300).await;
    let by_run = pending(&w, "nonesuch", Some(dead_run), false, 300).await;
    let live_t = pending(&w, &live_turn.to_string(), None, false, 300).await;
    let live_r = pending(&w, "nonesuch", Some(live_run), false, 300).await;
    let parked = pending(&w, &dead_turn.to_string(), None, true, 300).await;
    let unattributed = pending(&w, "nonesuch", None, false, 300).await;
    let stale = pending(&w, "nonesuch", None, false, -31).await;
    let n = ar::cancel_pending_for_dead_owners(&w.pool, &[dead], ar::STALE_PENDING_AFTER)
        .await
        .unwrap();
    assert_eq!(n, 3);
    let cancelled = (
        "cancelled".to_string(),
        Some("coordinator_restart".to_string()),
    );
    for id in [by_turn, by_run, stale] {
        assert_eq!(state_of(&w, id).await, cancelled);
    }
    for id in [live_t, live_r, parked, unattributed] {
        assert_eq!(state_of(&w, id).await.0, "pending");
    }
}

#[tokio::test]
async fn cancel_pending_for_dead_owners_gives_up_on_a_locked_row_within_the_lock_timeout() {
    let w = world().await;
    let dead = Uuid::new_v4();
    let turn = running(&w, dead, 60).await;
    let id = pending(&w, &turn.to_string(), None, false, 300).await;
    let mut holder = w.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM approval_request WHERE id = $1 FOR UPDATE")
        .bind(id)
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    let started = std::time::Instant::now();
    let r = ar::cancel_pending_for_dead_owners(&w.pool, &[dead], ar::STALE_PENDING_AFTER).await;
    assert!(r.is_err(), "a locked row fails the call: {r:?}");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(state_of(&w, id).await.0, "pending");
    holder.rollback().await.unwrap();
    let n = ar::cancel_pending_for_dead_owners(&w.pool, &[dead], ar::STALE_PENDING_AFTER)
        .await
        .unwrap();
    assert_eq!(n, 1);
    assert_eq!(state_of(&w, id).await.0, "cancelled");
}

#[tokio::test]
async fn a_pending_approval_of_an_ended_dead_turn_is_left_to_the_stale_clause() {
    let w = world().await;
    let dead = Uuid::new_v4();
    let turn = running(&w, dead, 60).await;
    sqlx::query(
        "UPDATE turn SET state = 'ended', end_reason = 'completed', ended_at = now() WHERE id = $1",
    )
    .bind(turn)
    .execute(&w.pool)
    .await
    .unwrap();
    let fresh = pending(&w, &turn.to_string(), None, false, 300).await;
    let stale = pending(&w, &turn.to_string(), None, false, -31).await;
    let n = ar::cancel_pending_for_dead_owners(&w.pool, &[dead], ar::STALE_PENDING_AFTER)
        .await
        .unwrap();
    assert_eq!(n, 1);
    assert_eq!(state_of(&w, fresh).await.0, "pending");
    assert_eq!(state_of(&w, stale).await.0, "cancelled");
}

#[tokio::test]
async fn a_heartbeat_twelve_seconds_old_is_still_alive() {
    let w = world().await;
    let me = Uuid::new_v4();
    let peer = instance(&w, true).await;
    seen_ago(&w, peer, 12).await;
    running(&w, peer, 60).await;
    let owners = foreign_owners(&w.pool, me).await.unwrap();
    assert_eq!(
        owners,
        vec![ForeignOwner {
            owner: peer,
            row_alive: true,
            heartbeat_aged: false
        }]
    );
    let peers = ci::list_alive_peers(&w.pool).await.unwrap();
    assert!(peers.iter().any(|p| p.id == peer), "{peers:?}");
}

#[tokio::test]
async fn under_the_hold_a_live_owners_and_a_nil_owners_running_rows_wait_until_lapsed_more_than_60_seconds(
) {
    let w = world().await;
    let me = Uuid::new_v4();
    let live = instance(&w, true).await;
    let live_55 = running(&w, live, -55).await;
    let live_65 = running(&w, live, -65).await;
    let nil_55 = running(&w, NIL_OWNER, -55).await;
    let nil_65 = running(&w, NIL_OWNER, -65).await;
    let held = ClaimScope {
        me,
        dead_owners: &[],
        hold_resumable: true,
        claimable_queued: None,
    };
    assert_eq!(claim(&w, &held, 100, &[]).await, vec![live_65, nil_65]);
    let open = ClaimScope {
        hold_resumable: false,
        claimable_queued: None,
        ..held
    };
    assert_eq!(
        claim(&w, &open, 100, &[]).await,
        vec![live_55, live_65, nil_55, nil_65]
    );
}

#[tokio::test]
async fn an_approval_29_seconds_past_its_expiry_stays_pending() {
    let w = world().await;
    let near = pending(&w, "nonesuch", None, false, -29).await;
    let far = pending(&w, "nonesuch", None, false, -31).await;
    let n = ar::cancel_pending_for_dead_owners(&w.pool, &[], ar::STALE_PENDING_AFTER)
        .await
        .unwrap();
    assert_eq!(n, 1);
    assert_eq!(state_of(&w, near).await.0, "pending");
    assert_eq!(state_of(&w, far).await.0, "cancelled");
}

#[tokio::test]
async fn a_parked_agent_run_approval_of_a_dead_owner_is_left_alone() {
    let w = world().await;
    let dead = Uuid::new_v4();
    let run = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO agent_run (id, profile, mode, principal, conversation_id, channel_instance_id, conversation_ref, \
            parent_turn_id, parent_tool_use_id, status, profile_snapshot, effective_tools, task_text, owner_instance) \
         VALUES ($1, 'general', 'background', $2, $3, 'c1', 'room', $4, 'u', 'waiting', '{}', '[]', '', $5)",
    )
    .bind(run)
    .bind(w.user)
    .bind(w.conv)
    .bind(Uuid::new_v4().to_string())
    .bind(dead)
    .execute(&w.pool)
    .await
    .unwrap();
    let parked = pending(&w, "nonesuch", Some(run), true, 300).await;
    let live_row = pending(&w, "nonesuch", Some(run), false, 300).await;
    let n = ar::cancel_pending_for_dead_owners(&w.pool, &[dead], ar::STALE_PENDING_AFTER)
        .await
        .unwrap();
    assert_eq!(n, 1, "only the non-parked row of the dead run");
    assert_eq!(state_of(&w, parked).await.0, "pending");
    assert_eq!(state_of(&w, live_row).await.0, "cancelled");
}

#[tokio::test]
async fn foreign_owners_lists_the_owner_of_a_live_agent_run_that_owns_no_turn() {
    let w = world().await;
    let me = Uuid::new_v4();
    let (run_only, ended_run, own_run) = (Uuid::new_v4(), Uuid::new_v4(), me);
    for (owner, status) in [
        (run_only, "running"),
        (ended_run, "completed"),
        (own_run, "running"),
    ] {
        sqlx::query(
            "INSERT INTO agent_run (id, profile, mode, principal, conversation_id, channel_instance_id, conversation_ref, \
                parent_turn_id, parent_tool_use_id, status, profile_snapshot, effective_tools, task_text, owner_instance) \
             VALUES ($1, 'general', 'foreground', $2, $3, 'c1', 'room', $4, 'u', $5, '{}', '[]', '', $6)",
        )
        .bind(Uuid::new_v4())
        .bind(w.user)
        .bind(w.conv)
        .bind(Uuid::new_v4().to_string())
        .bind(status)
        .bind(owner)
        .execute(&w.pool)
        .await
        .unwrap();
    }
    let got = foreign_owners(&w.pool, me).await.unwrap();
    assert_eq!(
        got,
        vec![ForeignOwner {
            owner: run_only,
            row_alive: false,
            heartbeat_aged: false
        }]
    );
}

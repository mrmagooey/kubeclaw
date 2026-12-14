//! `coordinator_instance::owner_of_turn`, `owner_of_run` and `alive_peers` (HA R10 task 1): where a forwarder sends a call.

use kubeclaw_store::agent_run::{self, NewRun, RunStatus, StartedBy};
use kubeclaw_store::coordinator_instance::{
    self as ci, alive_peers, owner_of_run, owner_of_turn, register, NewInstance, OwnerRow,
};
use kubeclaw_store::turn;
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use serde_json::json;
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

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
    let conv = kubeclaw_store::conversation::load_or_create_conversation(&pool, "c1", "room")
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

fn instance(id: Uuid, ip: &str, gateway: i32, admin: i32) -> NewInstance {
    NewInstance {
        id,
        pod_name: format!("coordinator-{id}"),
        pod_ip: ip.into(),
        gateway_port: gateway,
        admin_port: admin,
        grpc_port: 9004,
        tls: false,
        binary_version: "0.1.0".into(),
        schema_version: 118,
        mode: "active".into(),
    }
}

async fn replica(w: &World, ip: &str, gateway: i32, admin: i32) -> Uuid {
    let id = Uuid::new_v4();
    register(&w.pool, &instance(id, ip, gateway, admin))
        .await
        .unwrap();
    id
}

async fn insert_turn(w: &World, id: Uuid, kind: &str, state: &str, owner: Uuid) {
    let end = if state == "ended" {
        "'completed'"
    } else {
        "NULL"
    };
    sqlx::query(&format!(
        "INSERT INTO turn (id, kind, channel_instance_id, conversation_ref, principal_id, state, end_reason, owner_instance, lease_until) \
         VALUES ($1, $2, 'c1', $3, $4, $5, {end}, $6, now() + interval '1 minute')"
    ))
    .bind(id)
    .bind(kind)
    .bind(format!("room-{id}"))
    .bind(w.user)
    .bind(state)
    .bind(owner)
    .execute(&w.pool)
    .await
    .unwrap();
}

fn row(id: Uuid, ip: &str, gateway: i32, admin: i32) -> OwnerRow {
    OwnerRow {
        instance: id,
        pod_ip: ip.into(),
        gateway_port: gateway,
        admin_port: admin,
    }
}

#[tokio::test]
async fn owner_of_turn_returns_the_alive_owner_with_its_ports() {
    let w = world().await;
    let owner = replica(&w, "10.1.2.3", 9002, 9003).await;
    let t = Uuid::new_v4();
    insert_turn(&w, t, "inbound", "running", owner).await;
    assert_eq!(
        owner_of_turn(&w.pool, &t.to_string()).await.unwrap(),
        Some(row(owner, "10.1.2.3", 9002, 9003))
    );
    let queued = Uuid::new_v4();
    insert_turn(&w, queued, "scheduled", "queued", owner).await;
    assert!(owner_of_turn(&w.pool, &queued.to_string())
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn owner_of_turn_is_none_for_an_ended_turn_a_missing_one_a_maintenance_row_and_a_non_uuid_id()
{
    let w = world().await;
    let owner = replica(&w, "10.1.2.3", 9002, 9003).await;
    let ended = Uuid::new_v4();
    insert_turn(&w, ended, "inbound", "ended", owner).await;
    let maint = Uuid::new_v4();
    insert_turn(&w, maint, "maintenance", "running", owner).await;
    assert_eq!(
        owner_of_turn(&w.pool, &ended.to_string()).await.unwrap(),
        None
    );
    assert_eq!(
        owner_of_turn(&w.pool, &maint.to_string()).await.unwrap(),
        None
    );
    assert_eq!(
        owner_of_turn(&w.pool, &Uuid::new_v4().to_string())
            .await
            .unwrap(),
        None
    );
    let live = Uuid::new_v4();
    insert_turn(&w, live, "inbound", "running", owner).await;
    for odd in [
        "turn-1",
        "",
        "{00000000-0000-0000-0000-000000000000}",
        "zzzzzzzz-zzzz-zzzz-zzzz-zzzzzzzzzzzz",
    ] {
        assert_eq!(owner_of_turn(&w.pool, odd).await.unwrap(), None, "{odd:?}");
    }
    assert_eq!(
        owner_of_turn(&w.pool, &live.to_string().to_uppercase())
            .await
            .unwrap(),
        None,
        "only the canonical lowercase text names a turn"
    );
}

#[tokio::test]
async fn owner_of_turn_is_none_when_the_owner_row_is_stopped_or_stale() {
    let w = world().await;
    let stopped = replica(&w, "10.0.0.1", 9002, 9003).await;
    let stale = replica(&w, "10.0.0.2", 9002, 9003).await;
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    insert_turn(&w, a, "inbound", "running", stopped).await;
    insert_turn(&w, b, "inbound", "running", stale).await;
    assert!(owner_of_turn(&w.pool, &a.to_string())
        .await
        .unwrap()
        .is_some());
    assert!(owner_of_turn(&w.pool, &b.to_string())
        .await
        .unwrap()
        .is_some());
    ci::mark_stopped(&w.pool, stopped).await.unwrap();
    sqlx::query("UPDATE coordinator_instance SET last_seen_at = now() - interval '20 seconds' WHERE id = $1")
        .bind(stale)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(owner_of_turn(&w.pool, &a.to_string()).await.unwrap(), None);
    assert_eq!(owner_of_turn(&w.pool, &b.to_string()).await.unwrap(), None);
}

#[tokio::test]
async fn owner_of_turn_follows_a_takeover_under_the_same_id() {
    let w = world().await;
    let first = replica(&w, "10.0.0.1", 9002, 9003).await;
    let second = replica(&w, "10.0.0.2", 8002, 8003).await;
    let t = Uuid::new_v4();
    insert_turn(&w, t, "inbound", "running", first).await;
    assert_eq!(
        owner_of_turn(&w.pool, &t.to_string())
            .await
            .unwrap()
            .map(|r| r.instance),
        Some(first)
    );
    assert!(turn::take_over(&w.pool, t, second, Duration::from_secs(60))
        .await
        .unwrap());
    assert_eq!(
        owner_of_turn(&w.pool, &t.to_string()).await.unwrap(),
        Some(row(second, "10.0.0.2", 8002, 8003))
    );
}

fn run_of(w: &World) -> NewRun {
    NewRun {
        chain_depth: 0,
        started_by: StartedBy::Model,
        started_via: None,
        approval_reachable: false,
        run_depth: 0,
        parent_run_id: None,
        api_key: None,
        attachments: vec![],
        id: None,
        profile: "general".into(),
        mode: "background".into(),
        principal: w.user,
        conversation_id: w.conv,
        channel_instance_id: "c1".into(),
        conversation_ref: "room".into(),
        parent_turn_id: "turn-1".into(),
        parent_tool_use_id: "tu-1".into(),
        task_id: None,
        status: RunStatus::Running,
        profile_snapshot: json!({"name": "general"}),
        effective_tools: json!(["echo"]),
        model: None,
        task_text: "look into it".into(),
    }
}

#[tokio::test]
async fn owner_of_run_uses_the_run_row_and_only_while_running() {
    let w = world().await;
    let owner = replica(&w, "10.4.4.4", 9002, 9003).await;
    let run = agent_run::insert(&w.pool, &run_of(&w), owner, Duration::from_secs(60), None)
        .await
        .unwrap();
    assert_eq!(
        owner_of_run(&w.pool, run).await.unwrap(),
        Some(row(owner, "10.4.4.4", 9002, 9003))
    );
    assert_eq!(owner_of_run(&w.pool, Uuid::new_v4()).await.unwrap(), None);
    sqlx::query("UPDATE agent_run SET status = 'waiting' WHERE id = $1")
        .bind(run)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(owner_of_run(&w.pool, run).await.unwrap(), None);
    sqlx::query("UPDATE agent_run SET status = 'running' WHERE id = $1")
        .bind(run)
        .execute(&w.pool)
        .await
        .unwrap();
    ci::mark_stopped(&w.pool, owner).await.unwrap();
    assert_eq!(owner_of_run(&w.pool, run).await.unwrap(), None);
}

#[tokio::test]
async fn alive_peers_excludes_me_and_dead_rows_in_id_order() {
    let w = world().await;
    let me = replica(&w, "10.0.0.1", 9002, 9003).await;
    let mut others = Vec::new();
    for n in 2..5 {
        others.push(replica(&w, &format!("10.0.0.{n}"), 9002, 9003).await);
    }
    let dead = replica(&w, "10.0.0.9", 9002, 9003).await;
    ci::mark_stopped(&w.pool, dead).await.unwrap();
    let stale = replica(&w, "10.0.0.8", 9002, 9003).await;
    sqlx::query("UPDATE coordinator_instance SET last_seen_at = now() - interval '20 seconds' WHERE id = $1")
        .bind(stale)
        .execute(&w.pool)
        .await
        .unwrap();
    others.sort();
    let got: Vec<Uuid> = alive_peers(&w.pool, me)
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.instance)
        .collect();
    assert_eq!(got, others);
}

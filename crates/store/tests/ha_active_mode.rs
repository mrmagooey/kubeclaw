//! HA R11 task 1: migration 0119, the owner lookups, activity rows keyset, drain and schema reads.

use chrono::{Duration as Dur, Utc};
use kubeclaw_store::agent_run::{self, NewRun, RunStatus, StartedBy};
use kubeclaw_store::coordinator_instance::{
    self as ci, activity_entry_principal, begin_drain, live_schema_peers, lookup_run_owner,
    lookup_turn_owner, owner_of_activity_run, owner_of_ended_turn, register, NewInstance,
    OwnerLookup, OwnerRow,
};
use kubeclaw_store::turn::{activity_rows, ActivityFilter, ActivityKey};
use kubeclaw_store::{
    applied_schema_version_or_none, known_schema_version, pending_migrations, run_migrations,
    run_migrations_through,
};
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

fn instance(id: Uuid, ip: &str, mode: &str) -> NewInstance {
    NewInstance {
        id,
        pod_name: format!("coordinator-{id}"),
        pod_ip: ip.into(),
        gateway_port: 9002,
        admin_port: 9003,
        grpc_port: 9004,
        tls: false,
        binary_version: "0.1.0".into(),
        schema_version: 119,
        mode: mode.into(),
    }
}

async fn replica(w: &World, ip: &str) -> Uuid {
    let id = Uuid::new_v4();
    register(&w.pool, &instance(id, ip, "active"))
        .await
        .unwrap();
    id
}

fn row(id: Uuid, ip: &str) -> OwnerRow {
    OwnerRow {
        instance: id,
        pod_ip: ip.into(),
        gateway_port: 9002,
        admin_port: 9003,
    }
}

/// A turn of `conv` for `principal`; `ended_ago` set means ended that many seconds ago.
async fn turn_row(
    w: &World,
    id: Uuid,
    kind: &str,
    ended_ago: Option<i64>,
    owner: Uuid,
    principal: Uuid,
    conv: Uuid,
) {
    let (state, reason, ended) = match ended_ago {
        Some(s) => (
            "ended",
            "'completed'",
            format!("now() - interval '{s} seconds'"),
        ),
        None => ("running", "NULL", "NULL".to_string()),
    };
    sqlx::query(&format!(
        "INSERT INTO turn (id, kind, channel_instance_id, conversation_ref, principal_id, conversation_id, state, end_reason, ended_at, \
                           owner_instance, lease_until, started_at) \
         VALUES ($1, $2, 'c1', $3, $4, $5, $6, {reason}, {ended}, $7, now() + interval '1 minute', now() - interval '1 hour')"
    ))
    .bind(id)
    .bind(kind)
    .bind(format!("room-{id}"))
    .bind(principal)
    .bind(conv)
    .bind(state)
    .bind(owner)
    .execute(&w.pool)
    .await
    .unwrap();
}

async fn turn_of(w: &World, kind: &str, ended_ago: Option<i64>, owner: Uuid) -> Uuid {
    let id = Uuid::new_v4();
    turn_row(w, id, kind, ended_ago, owner, w.user, w.conv).await;
    id
}

async fn exec(w: &World, sql: &str, id: Uuid) {
    sqlx::query(sql).bind(id).execute(&w.pool).await.unwrap();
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
async fn migration_0119_adds_the_partial_index_and_the_column() {
    let w = world().await;
    let defs: Vec<(String, String)> = sqlx::query_as(
        "SELECT indexname, indexdef FROM pg_indexes WHERE indexname IN ('schedule_last_turn_id_idx', 'agent_run_activity_turn_id_idx') ORDER BY indexname",
    )
    .fetch_all(&w.pool)
    .await
    .unwrap();
    assert_eq!(defs.len(), 2, "{defs:?}");
    assert!(
        defs[0].1.contains("(activity_turn_id)")
            && defs[0].1.contains("WHERE (activity_turn_id IS NOT NULL)"),
        "{defs:?}"
    );
    assert!(
        defs[1].1.contains("(last_turn_id)")
            && defs[1].1.contains("WHERE (last_turn_id IS NOT NULL)"),
        "{defs:?}"
    );
    let col: (String, String) = sqlx::query_as(
        "SELECT data_type, is_nullable FROM information_schema.columns WHERE table_name = 'agent_run' AND column_name = 'activity_turn_id'",
    )
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(col, ("text".to_string(), "YES".to_string()));
}

#[tokio::test]
async fn lookup_turn_owner_tells_ended_from_no_live_owner() {
    let w = world().await;
    let alive = replica(&w, "10.1.1.1").await;
    let dead = replica(&w, "10.1.1.2").await;
    ci::mark_stopped(&w.pool, dead).await.unwrap();
    let running = turn_of(&w, "inbound", None, alive).await;
    assert_eq!(
        lookup_turn_owner(&w.pool, &running.to_string())
            .await
            .unwrap(),
        OwnerLookup::Alive(row(alive, "10.1.1.1"))
    );
    let ended = turn_of(&w, "inbound", Some(5), alive).await;
    assert_eq!(
        lookup_turn_owner(&w.pool, &ended.to_string())
            .await
            .unwrap(),
        OwnerLookup::Ended
    );
    // Ended wins even when the last owner is gone.
    let ended_dead = turn_of(&w, "inbound", Some(5), dead).await;
    assert_eq!(
        lookup_turn_owner(&w.pool, &ended_dead.to_string())
            .await
            .unwrap(),
        OwnerLookup::Ended
    );
    let orphan = turn_of(&w, "inbound", None, dead).await;
    assert_eq!(
        lookup_turn_owner(&w.pool, &orphan.to_string())
            .await
            .unwrap(),
        OwnerLookup::NoLiveOwner
    );
    let maintenance = turn_of(&w, "maintenance", None, alive).await;
    assert_eq!(
        lookup_turn_owner(&w.pool, &maintenance.to_string())
            .await
            .unwrap(),
        OwnerLookup::NoLiveOwner
    );
    assert_eq!(
        lookup_turn_owner(&w.pool, &Uuid::new_v4().to_string())
            .await
            .unwrap(),
        OwnerLookup::NoLiveOwner
    );
    assert_eq!(
        lookup_turn_owner(&w.pool, "not-a-uuid").await.unwrap(),
        OwnerLookup::NoLiveOwner
    );
    // The old signature keeps its meaning.
    assert_eq!(
        kubeclaw_store::coordinator_instance::owner_of_turn(&w.pool, &running.to_string())
            .await
            .unwrap(),
        Some(row(alive, "10.1.1.1"))
    );
    assert_eq!(
        kubeclaw_store::coordinator_instance::owner_of_turn(&w.pool, &ended.to_string())
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn lookup_run_owner_tells_a_finished_run_from_a_dead_owner() {
    let w = world().await;
    let alive = replica(&w, "10.2.2.2").await;
    let run = agent_run::insert(&w.pool, &run_of(&w), alive, Duration::from_secs(60), None)
        .await
        .unwrap();
    assert_eq!(
        lookup_run_owner(&w.pool, run).await.unwrap(),
        OwnerLookup::Alive(row(alive, "10.2.2.2"))
    );
    exec(
        &w,
        "UPDATE agent_run SET status = 'completed' WHERE id = $1",
        run,
    )
    .await;
    assert_eq!(
        lookup_run_owner(&w.pool, run).await.unwrap(),
        OwnerLookup::Ended
    );
    exec(
        &w,
        "UPDATE agent_run SET status = 'running' WHERE id = $1",
        run,
    )
    .await;
    ci::mark_stopped(&w.pool, alive).await.unwrap();
    assert_eq!(
        lookup_run_owner(&w.pool, run).await.unwrap(),
        OwnerLookup::NoLiveOwner
    );
    assert_eq!(
        lookup_run_owner(&w.pool, Uuid::new_v4()).await.unwrap(),
        OwnerLookup::NoLiveOwner
    );
}

#[tokio::test]
async fn owner_of_ended_turn_finds_an_alive_last_owner_within_since_only() {
    let w = world().await;
    let alive = replica(&w, "10.3.3.3").await;
    let dead = replica(&w, "10.3.3.4").await;
    ci::mark_stopped(&w.pool, dead).await.unwrap();
    let since = Utc::now() - Dur::seconds(60);
    let fresh = turn_of(&w, "inbound", Some(10), alive).await;
    let old = turn_of(&w, "inbound", Some(600), alive).await;
    let orphan = turn_of(&w, "inbound", Some(10), dead).await;
    let running = turn_of(&w, "inbound", None, alive).await;
    let maintenance = turn_of(&w, "maintenance", Some(10), alive).await;
    let find = |id: Uuid| {
        let pool = w.pool.clone();
        async move {
            owner_of_ended_turn(&pool, &id.to_string(), since)
                .await
                .unwrap()
        }
    };
    assert_eq!(find(fresh).await, Some(row(alive, "10.3.3.3")));
    assert_eq!(find(old).await, None);
    assert_eq!(find(orphan).await, None);
    assert_eq!(find(running).await, None);
    assert_eq!(find(maintenance).await, None);
    assert_eq!(
        owner_of_ended_turn(&w.pool, "not-a-uuid", since)
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn owner_of_activity_run_matches_the_column_and_needs_an_alive_owner() {
    let w = world().await;
    let alive = replica(&w, "10.4.4.4").await;
    let run = agent_run::insert(&w.pool, &run_of(&w), alive, Duration::from_secs(60), None)
        .await
        .unwrap();
    assert_eq!(
        owner_of_activity_run(&w.pool, "entry-1").await.unwrap(),
        None
    );
    sqlx::query("UPDATE agent_run SET activity_turn_id = 'entry-1' WHERE id = $1")
        .bind(run)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        owner_of_activity_run(&w.pool, "entry-1").await.unwrap(),
        Some(row(alive, "10.4.4.4"))
    );
    assert_eq!(
        owner_of_activity_run(&w.pool, "entry-2").await.unwrap(),
        None
    );
    // Any run status.
    exec(
        &w,
        "UPDATE agent_run SET status = 'completed' WHERE id = $1",
        run,
    )
    .await;
    assert_eq!(
        owner_of_activity_run(&w.pool, "entry-1").await.unwrap(),
        Some(row(alive, "10.4.4.4"))
    );
    ci::mark_stopped(&w.pool, alive).await.unwrap();
    assert_eq!(
        owner_of_activity_run(&w.pool, "entry-1").await.unwrap(),
        None
    );
}

#[tokio::test]
async fn activity_entry_principal_reads_the_turn_then_the_run_and_misses_cleanly() {
    let w = world().await;
    let owner = replica(&w, "10.6.6.6").await;
    let bob = insert_user(&w.pool, "bob", None, "active").await;
    // The turn branch: a turn row's own id.
    let turn = Uuid::new_v4();
    turn_row(&w, turn, "inbound", None, owner, bob, w.conv).await;
    assert_eq!(
        activity_entry_principal(&w.pool, &turn.to_string())
            .await
            .unwrap(),
        Some(bob)
    );
    // The run branch: a background run's activity entry id, which no turn row holds.
    let run = agent_run::insert(&w.pool, &run_of(&w), owner, Duration::from_secs(60), None)
        .await
        .unwrap();
    let entry = Uuid::new_v4().to_string();
    sqlx::query("UPDATE agent_run SET activity_turn_id = $2 WHERE id = $1")
        .bind(run)
        .bind(&entry)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        activity_entry_principal(&w.pool, &entry).await.unwrap(),
        Some(w.user)
    );
    // Misses: an unknown uuid, a non-uuid id (never a cast error), and a turn id in upper case (not canonical).
    for miss in [
        Uuid::new_v4().to_string(),
        "entry-1".to_string(),
        turn.to_string().to_uppercase(),
    ] {
        assert_eq!(
            activity_entry_principal(&w.pool, &miss).await.unwrap(),
            None,
            "{miss}"
        );
    }
}

#[tokio::test]
async fn set_activity_turn_id_is_owner_and_execution_conditional() {
    let w = world().await;
    let owner = replica(&w, "10.5.5.5").await;
    let run = agent_run::insert(&w.pool, &run_of(&w), owner, Duration::from_secs(60), None)
        .await
        .unwrap();
    let stored = |pool: PgPool| async move {
        sqlx::query_scalar::<_, Option<String>>(
            "SELECT activity_turn_id FROM agent_run WHERE id = $1",
        )
        .bind(run)
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    assert!(
        !agent_run::set_activity_turn_id(&w.pool, run, Uuid::new_v4(), 0, "x")
            .await
            .unwrap()
    );
    assert!(
        !agent_run::set_activity_turn_id(&w.pool, run, owner, 1, "x")
            .await
            .unwrap()
    );
    assert_eq!(stored(w.pool.clone()).await, None);
    assert!(
        agent_run::set_activity_turn_id(&w.pool, run, owner, 0, "entry-1")
            .await
            .unwrap()
    );
    assert_eq!(stored(w.pool.clone()).await.as_deref(), Some("entry-1"));
    exec(
        &w,
        "UPDATE agent_run SET status = 'completed' WHERE id = $1",
        run,
    )
    .await;
    assert!(
        !agent_run::set_activity_turn_id(&w.pool, run, owner, 0, "entry-2")
            .await
            .unwrap()
    );
    assert_eq!(stored(w.pool.clone()).await.as_deref(), Some("entry-1"));
}

#[tokio::test]
async fn begin_drain_sets_draining_clears_ready_and_admitted_by_in_one_transaction() {
    let w = world().await;
    let me = replica(&w, "10.6.6.6").await;
    let peer = replica(&w, "10.6.6.7").await;
    ci::mark_ready(&w.pool, me).await.unwrap();
    ci::mark_ready(&w.pool, peer).await.unwrap();
    let mine = turn_of(&w, "inbound", None, me).await;
    let queued_mine = turn_of(&w, "inbound", None, me).await;
    let queued_peer = turn_of(&w, "inbound", None, peer).await;
    for (id, who) in [(queued_mine, me), (queued_peer, peer)] {
        sqlx::query("UPDATE turn SET state = 'queued', admitted_by = $2 WHERE id = $1")
            .bind(id)
            .bind(who)
            .execute(&w.pool)
            .await
            .unwrap();
    }
    sqlx::query("UPDATE turn SET admitted_by = $2 WHERE id = $1")
        .bind(mine)
        .bind(me)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(begin_drain(&w.pool, me).await.unwrap(), 1);
    let admitted = |id: Uuid| {
        let pool = w.pool.clone();
        async move {
            sqlx::query_scalar::<_, Option<Uuid>>("SELECT admitted_by FROM turn WHERE id = $1")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    assert_eq!(admitted(queued_mine).await, None);
    assert_eq!(admitted(queued_peer).await, Some(peer));
    assert_eq!(
        admitted(mine).await,
        Some(me),
        "only queued rows are cleared"
    );
    let views = ci::list(&w.pool).await.unwrap();
    let mine_view = views.iter().find(|v| v.id == me).unwrap();
    let peer_view = views.iter().find(|v| v.id == peer).unwrap();
    assert!(mine_view.draining_since.is_some() && mine_view.ready_since.is_none());
    assert!(peer_view.draining_since.is_none() && peer_view.ready_since.is_some());
    // Idempotent: a second call keeps the first draining_since and clears nothing more.
    let first = mine_view.draining_since;
    assert_eq!(begin_drain(&w.pool, me).await.unwrap(), 0);
    let again = ci::list(&w.pool)
        .await
        .unwrap()
        .into_iter()
        .find(|v| v.id == me)
        .unwrap();
    assert_eq!(again.draining_since, first);
}

#[tokio::test]
async fn live_schema_peers_lists_alive_rows_and_is_empty_without_the_table() {
    let w = world().await;
    assert!(live_schema_peers(&w.pool).await.unwrap().is_empty());
    let a = Uuid::new_v4();
    let b = Uuid::new_v4();
    register(&w.pool, &instance(a, "10.7.7.1", "active"))
        .await
        .unwrap();
    register(&w.pool, &instance(b, "10.7.7.2", "single"))
        .await
        .unwrap();
    let gone = replica(&w, "10.7.7.3").await;
    ci::mark_stopped(&w.pool, gone).await.unwrap();
    let mut peers = live_schema_peers(&w.pool).await.unwrap();
    peers.sort_by_key(|p| p.id);
    let mut want = vec![(a, "active"), (b, "single")];
    want.sort();
    assert_eq!(
        peers
            .iter()
            .map(|p| (p.id, p.mode.as_str()))
            .collect::<Vec<_>>(),
        want
    );
    assert!(peers.iter().all(|p| p.schema_version == 119));

    // An empty database and one migrated only through 0109 have no table: an empty list, not an error.
    let (empty, _g) = kubeclaw_test_support::empty_db_with(
        sqlx::postgres::PgPoolOptions::new().max_connections(2),
    )
    .await;
    assert!(live_schema_peers(&empty).await.unwrap().is_empty());
    let (old, _g2) = kubeclaw_test_support::empty_db_with(
        sqlx::postgres::PgPoolOptions::new().max_connections(2),
    )
    .await;
    run_migrations_through(&old, 109).await.unwrap();
    assert!(live_schema_peers(&old).await.unwrap().is_empty());
}

#[tokio::test]
async fn applied_schema_version_or_none_is_none_on_an_empty_database() {
    let (empty, _g) = kubeclaw_test_support::empty_db_with(
        sqlx::postgres::PgPoolOptions::new().max_connections(2),
    )
    .await;
    assert_eq!(applied_schema_version_or_none(&empty).await.unwrap(), None);
    run_migrations_through(&empty, 109).await.unwrap();
    assert_eq!(
        applied_schema_version_or_none(&empty).await.unwrap(),
        Some(109)
    );
}

#[tokio::test]
async fn pending_migrations_is_true_through_118_and_false_after_run_migrations() {
    let (pool, _g) = kubeclaw_test_support::empty_db_with(
        sqlx::postgres::PgPoolOptions::new().max_connections(2),
    )
    .await;
    assert!(
        pending_migrations(&pool).await.unwrap(),
        "an empty database has everything pending"
    );
    run_migrations_through(&pool, 118).await.unwrap();
    assert!(pending_migrations(&pool).await.unwrap());
    run_migrations(&pool).await.unwrap();
    assert!(!pending_migrations(&pool).await.unwrap());
}

#[test]
fn known_schema_version_is_the_highest_migration() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/migrations");
    let highest = std::fs::read_dir(dir)
        .expect("read the migrations directory")
        .map(|entry| {
            entry
                .expect("read a migrations directory entry")
                .file_name()
        })
        .filter_map(|name| {
            let name = name.to_string_lossy().into_owned();
            if !name.ends_with(".sql") {
                return None;
            }
            let digits: String = name.chars().take_while(|c| c.is_ascii_digit()).collect();
            digits.parse::<i64>().ok()
        })
        .max()
        .expect("at least one numbered migration");
    assert_eq!(known_schema_version(), highest);
}

#[tokio::test]
async fn activity_rows_pages_with_the_keyset_and_neither_repeats_nor_skips() {
    let w = world().await;
    let owner = Uuid::new_v4();
    // 600 rows: a third unfinished, the rest ended.
    for i in 0..600i64 {
        let ended = if i % 3 == 0 { None } else { Some(10 + (i % 7)) };
        turn_of(&w, "inbound", ended, owner).await;
    }
    // Groups of 50 rows share one `at` (one fixed second each), so the id tiebreak decides inside a group. The page size 97 puts a
    // page boundary inside a tied group in both the unfinished block (rows 0..200: boundaries 97, 194) and the ended block (200..600).
    for (state_filter, column) in [("<> 'ended'", "started_at"), ("= 'ended'", "ended_at")] {
        sqlx::query(&format!(
            "UPDATE turn t SET {column} = now() - interval '20 seconds' - (n.rn / 50) * interval '1 second' \
             FROM (SELECT id, (row_number() OVER (ORDER BY id) - 1) AS rn FROM turn WHERE state {state_filter}) n WHERE t.id = n.id"
        ))
        .execute(&w.pool)
        .await
        .unwrap();
    }
    let tied: i64 = sqlx::query_scalar(
        "SELECT max(c) FROM (SELECT count(*) AS c FROM turn GROUP BY state = 'ended', COALESCE(ended_at, started_at)) g",
    )
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert!(tied >= 50, "groups share one `at`: {tied}");
    let since = Utc::now() - Dur::seconds(300);
    let all = activity_rows(
        &w.pool,
        since,
        None,
        &[],
        ActivityFilter::Operator,
        None,
        1000,
    )
    .await
    .unwrap();
    // The one-statement list is capped at the store maximum; page through to read all 600.
    let mut seen: Vec<Uuid> = Vec::new();
    let mut after: Option<ActivityKey> = None;
    loop {
        let page = activity_rows(
            &w.pool,
            since,
            None,
            &[],
            ActivityFilter::Operator,
            after.as_ref(),
            97,
        )
        .await
        .unwrap();
        if page.is_empty() {
            break;
        }
        let last = page.last().unwrap();
        after = Some(ActivityKey {
            ended: last.state == "ended",
            at: last.ended_at.unwrap_or(last.started_at),
            id: last.turn_id.to_string(),
        });
        seen.extend(page.iter().map(|r| r.turn_id));
    }
    assert_eq!(seen.len(), 600);
    let mut dedup = seen.clone();
    dedup.sort();
    dedup.dedup();
    assert_eq!(dedup.len(), 600, "no repeats");
    // The paged order equals the single-statement order over the first rows.
    let head: Vec<Uuid> = all.iter().map(|r| r.turn_id).collect();
    assert_eq!(&seen[..head.len()], &head[..]);
}

#[tokio::test]
async fn the_members_branch_requires_activity_members() {
    let w = world().await;
    let owner = Uuid::new_v4();
    let carol = insert_user(&w.pool, "carol", None, "active").await;
    let room =
        kubeclaw_store::conversation::load_or_create_conversation(&w.pool, "c1", "other-room")
            .await
            .unwrap()
            .0;
    let theirs = Uuid::new_v4();
    turn_row(&w, theirs, "inbound", None, owner, w.user, room).await;
    let members = [room];
    let read = |pool: PgPool| async move {
        activity_rows(
            &pool,
            Utc::now() - Dur::seconds(300),
            None,
            &[],
            ActivityFilter::Reader {
                principal: carol,
                members: &members,
            },
            None,
            100,
        )
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.turn_id)
        .collect::<Vec<_>>()
    };
    assert!(
        read(w.pool.clone()).await.is_empty(),
        "default output has activity_members false"
    );
    sqlx::query(
        "UPDATE channel_instance SET output = '{\"activity_members\": false}' WHERE id = 'c1'",
    )
    .execute(&w.pool)
    .await
    .unwrap();
    assert!(read(w.pool.clone()).await.is_empty());
    sqlx::query(
        "UPDATE channel_instance SET output = '{\"activity_members\": true}' WHERE id = 'c1'",
    )
    .execute(&w.pool)
    .await
    .unwrap();
    assert_eq!(read(w.pool.clone()).await, vec![theirs]);
}

#[tokio::test]
async fn the_delegate_filter_returns_only_the_owners_rows() {
    let w = world().await;
    let owner = Uuid::new_v4();
    let bob = insert_user(&w.pool, "bob", None, "active").await;
    let alices = turn_of(&w, "inbound", None, owner).await;
    let bobs = Uuid::new_v4();
    turn_row(&w, bobs, "inbound", None, owner, bob, w.conv).await;
    let since = Utc::now() - Dur::seconds(300);
    let ids = |rows: Vec<kubeclaw_store::turn::ActivityRow>| {
        rows.into_iter().map(|r| r.turn_id).collect::<Vec<_>>()
    };
    let only_alice = activity_rows(
        &w.pool,
        since,
        None,
        &[],
        ActivityFilter::Delegate { owners: &[w.user] },
        None,
        100,
    )
    .await
    .unwrap();
    assert_eq!(ids(only_alice), vec![alices]);
    let none = activity_rows(
        &w.pool,
        since,
        None,
        &[],
        ActivityFilter::Delegate { owners: &[] },
        None,
        100,
    )
    .await
    .unwrap();
    assert!(none.is_empty());
}

async fn pending_run(w: &World, owner: Uuid) -> Uuid {
    let task = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, \
            conversation_ref, conversation_id, origin_turn_id, description, status, deadline_at) \
         VALUES ($1, 'agent', 'general', $2, $2, $3, 'c1', 'room', $4, 't1', 'subagent', 'running', now() + interval '1 hour')",
    )
    .bind(task)
    .bind(format!("agent:{task}"))
    .bind(w.user)
    .bind(w.conv)
    .execute(&w.pool)
    .await
    .unwrap();
    let mut new = run_of(w);
    new.task_id = Some(task);
    new.status = RunStatus::Pending;
    agent_run::insert(&w.pool, &new, owner, Duration::from_secs(60), None)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_pending_or_waiting_run_is_never_cached_as_ended() {
    let w = world().await;
    let owner = replica(&w, "10.4.4.4").await;
    // pending: not terminal, so "no live owner", never `Ended`; once claimed the owner is alive.
    let run = pending_run(&w, owner).await;
    assert_eq!(
        lookup_run_owner(&w.pool, run).await.unwrap(),
        OwnerLookup::NoLiveOwner
    );
    let got = agent_run::claim_pending(&w.pool, 10, owner, Duration::from_secs(60))
        .await
        .unwrap();
    assert!(got.iter().any(|r| r.id == run));
    assert_eq!(
        lookup_run_owner(&w.pool, run).await.unwrap(),
        OwnerLookup::Alive(row(owner, "10.4.4.4"))
    );
    // waiting (parked on an approval): same, and resuming makes it alive again.
    exec(
        &w,
        "UPDATE agent_run SET status = 'waiting' WHERE id = $1",
        run,
    )
    .await;
    assert_eq!(
        lookup_run_owner(&w.pool, run).await.unwrap(),
        OwnerLookup::NoLiveOwner
    );
    exec(
        &w,
        "UPDATE agent_run SET status = 'running' WHERE id = $1",
        run,
    )
    .await;
    assert_eq!(
        lookup_run_owner(&w.pool, run).await.unwrap(),
        OwnerLookup::Alive(row(owner, "10.4.4.4"))
    );
}

//! `kubeclaw_store::run_export` (docs/specs/2026-12-30-v2-run-file-export.md 8.3 step 2b, 8.5, 8.9, 8.10): reservation under caps,
//! the owner rule, listing, the sweep batches and the erase hooks.
use chrono::{DateTime, Utc};
use kubeclaw_store::conversation::load_or_create_conversation;
use kubeclaw_store::run_export::{
    self, Anchor, ExportCaps, ListFilter, NewExport, Order, Reserved, States, ANCHOR_MAX_FILES,
    READY,
};
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

const RETAIN: Duration = Duration::from_secs(3600);
const NO_CAPS: ExportCaps = ExportCaps {
    anchor_bytes: 1 << 40,
    principal_bytes: 0,
    total_bytes: 0,
};

struct World {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    user: Uuid,
    conv: Uuid,
}

async fn world() -> World {
    let (pool, g) = kubeclaw_test_support::fresh_db_with(
        sqlx::postgres::PgPoolOptions::new().max_connections(6),
    )
    .await;
    insert_channel(&pool, "chan-1", "none").await;
    let user = insert_user(&pool, "alice", None, "active").await;
    let conv = load_or_create_conversation(&pool, "chan-1", "c1")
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

async fn task(w: &World, source: &str, capability: &str, principal: Uuid) -> Uuid {
    // A model-started task (`agent`) has the key shape `agent:<id>` (task_agent_key_shape).
    let id = Uuid::new_v4();
    let key = if source == "agent" {
        format!("agent:{id}")
    } else {
        id.to_string()
    };
    sqlx::query_scalar(
        "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, conversation_ref, conversation_id, \
                           origin_turn_id, description, deadline_at) \
         VALUES ($6, $1, $2, $3, $3, $4, 'chan-1', 'c1', $5, 't0', 'a task', now() + interval '1 hour') RETURNING id",
    )
    .bind(source)
    .bind(capability)
    .bind(key)
    .bind(principal)
    .bind(w.conv)
    .bind(id)
    .fetch_one(&w.pool)
    .await
    .unwrap()
}

/// Ends the task `ago` seconds in the past (a cancelled task satisfies every shape CHECK with the fewest columns).
async fn end_task(w: &World, id: Uuid, ago: i64) {
    sqlx::query(
        "UPDATE task SET status = 'cancelled', cancelled_by = 'admin:x', ended_at = now() - make_interval(secs => $2) WHERE id = $1",
    )
    .bind(id)
    .bind(ago as f64)
    .execute(&w.pool)
    .await
    .unwrap();
}

async fn run(w: &World, started_via: Option<&str>, status: &str) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO agent_run (id, profile, mode, principal, conversation_id, channel_instance_id, conversation_ref, parent_turn_id, \
                                parent_tool_use_id, status, profile_snapshot, effective_tools, task_text, started_via, started_by) \
         VALUES ($1, 'general', 'foreground', $2, $3, 'chan-1', 'c1', 'p1', 'u', $4, '{}', '[]', '', $5, CASE WHEN $5::text IS NULL THEN 'model' ELSE 'capability' END)",
    )
    .bind(id)
    .bind(w.user)
    .bind(w.conv)
    .bind(status)
    .bind(started_via)
    .execute(&w.pool)
    .await
    .unwrap();
    id
}

async fn end_run(w: &World, id: Uuid, ago: i64) {
    sqlx::query("UPDATE agent_run SET status = 'completed', ended_at = now() - make_interval(secs => $2) WHERE id = $1")
        .bind(id)
        .bind(ago as f64)
        .execute(&w.pool)
        .await
        .unwrap();
}

fn new<'a>(
    id: Uuid,
    anchor: &'a Anchor,
    principal: Uuid,
    size: i64,
    key: &'a str,
) -> NewExport<'a> {
    NewExport {
        id,
        anchor,
        principal,
        conversation_id: None,
        run_id: None,
        sandbox: "box",
        path: "a.txt",
        size,
        object_key: key,
    }
}

/// Reserves one file and returns its id; the key is derived from the id.
async fn reserve_ok(w: &World, anchor: &Anchor, size: i64) -> Uuid {
    let id = Uuid::new_v4();
    let key = format!("p/{id}");
    let r = run_export::reserve(&w.pool, &new(id, anchor, w.user, size, &key), NO_CAPS)
        .await
        .unwrap();
    assert!(matches!(r, Reserved::Ok { .. }), "{r:?}");
    id
}

async fn ready(w: &World, anchor: &Anchor, size: i64) -> Uuid {
    let id = reserve_ok(w, anchor, size).await;
    assert!(run_export::commit(&w.pool, id, &[7u8; 32]).await.unwrap());
    id
}

async fn state_and_path(w: &World, id: Uuid) -> (String, String) {
    sqlx::query_as("SELECT state, path FROM run_export WHERE id = $1")
        .bind(id)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn reserve_records_the_owning_capability_of_a_capability_task() {
    let w = world().await;
    let t = task(&w, "capability", "echo", w.user).await;
    let id = Uuid::new_v4();
    let anchor = Anchor::Task(t);
    let r = run_export::reserve(&w.pool, &new(id, &anchor, w.user, 10, "k/1"), NO_CAPS)
        .await
        .unwrap();
    assert_eq!(
        r,
        Reserved::Ok {
            capability: Some("echo".into())
        }
    );
    let row = run_export::get(&w.pool, id, RETAIN).await.unwrap().unwrap();
    assert_eq!(row.capability.as_deref(), Some("echo"));
    assert_eq!(row.state, "uploading");
    assert_eq!(row.anchor, anchor);
    assert_eq!(
        run_export::owner_of(&w.pool, &anchor)
            .await
            .unwrap()
            .as_deref(),
        Some("echo")
    );
}

#[tokio::test]
async fn reserve_records_no_capability_for_a_model_task_and_a_turn() {
    let w = world().await;
    let t = task(&w, "agent", "general", w.user).await;
    let (a, b) = (Anchor::Task(t), Anchor::Turn("turn-1".into()));
    assert_eq!(
        run_export::reserve(&w.pool, &new(Uuid::new_v4(), &a, w.user, 1, "k/a"), NO_CAPS)
            .await
            .unwrap(),
        Reserved::Ok { capability: None }
    );
    assert_eq!(
        run_export::reserve(&w.pool, &new(Uuid::new_v4(), &b, w.user, 1, "k/b"), NO_CAPS)
            .await
            .unwrap(),
        Reserved::Ok { capability: None }
    );
    assert_eq!(run_export::owner_of(&w.pool, &a).await.unwrap(), None);
    assert_eq!(run_export::owner_of(&w.pool, &b).await.unwrap(), None);
}

#[tokio::test]
async fn reserve_reads_started_via_for_a_run_anchor() {
    let w = world().await;
    let by_cap = Anchor::Run(run(&w, Some("capability:echo"), "running").await);
    let plain = Anchor::Run(run(&w, None, "running").await);
    assert_eq!(
        run_export::reserve(
            &w.pool,
            &new(Uuid::new_v4(), &by_cap, w.user, 1, "k/a"),
            NO_CAPS
        )
        .await
        .unwrap(),
        Reserved::Ok {
            capability: Some("echo".into())
        }
    );
    assert_eq!(
        run_export::reserve(
            &w.pool,
            &new(Uuid::new_v4(), &plain, w.user, 1, "k/b"),
            NO_CAPS
        )
        .await
        .unwrap(),
        Reserved::Ok { capability: None }
    );
    assert_eq!(
        run_export::owner_of(&w.pool, &by_cap)
            .await
            .unwrap()
            .as_deref(),
        Some("echo")
    );
    assert_eq!(run_export::owner_of(&w.pool, &plain).await.unwrap(), None);
}

#[tokio::test]
async fn reserve_refuses_an_ended_anchor() {
    let w = world().await;
    let t = task(&w, "capability", "echo", w.user).await;
    end_task(&w, t, 0).await;
    let r = run(&w, None, "running").await;
    end_run(&w, r, 0).await;
    for (anchor, key) in [
        (Anchor::Task(t), "k/t"),
        (Anchor::Run(r), "k/r"),
        (Anchor::Run(Uuid::new_v4()), "k/gone"),
        (Anchor::Task(Uuid::new_v4()), "k/none"),
    ] {
        let got = run_export::reserve(
            &w.pool,
            &new(Uuid::new_v4(), &anchor, w.user, 1, key),
            NO_CAPS,
        )
        .await
        .unwrap();
        assert_eq!(got, Reserved::AnchorGone, "{anchor:?}");
    }
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM run_export")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(rows, 0);
}

#[tokio::test]
async fn reserve_refuses_a_conversation_that_was_erased_for_every_anchor_kind() {
    let w = world().await;
    // The anchors live in c1; the exports name c2, which is erased first.
    let t = task(&w, "capability", "echo", w.user).await;
    let r = run(&w, None, "running").await;
    let conv2 = load_or_create_conversation(&w.pool, "chan-1", "c2")
        .await
        .unwrap()
        .0;
    kubeclaw_store::conversation::erase(&w.pool, "chan-1", "c2")
        .await
        .unwrap()
        .expect("c2 is erased");
    for (anchor, key) in [
        (Anchor::Task(t), "k/t"),
        (Anchor::Run(r), "k/r"),
        (Anchor::Turn("turn-c2".into()), "k/turn"),
    ] {
        let got = run_export::reserve(
            &w.pool,
            &NewExport {
                conversation_id: Some(conv2),
                ..new(Uuid::new_v4(), &anchor, w.user, 1, key)
            },
            NO_CAPS,
        )
        .await
        .unwrap();
        assert_eq!(got, Reserved::AnchorGone, "{anchor:?}");
    }
    // A reservation that waits behind an erase holding the conversation row finds it gone once the erase commits.
    let conv3 = load_or_create_conversation(&w.pool, "chan-1", "c3")
        .await
        .unwrap()
        .0;
    let mut eraser = w.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM conversation WHERE id = $1 FOR UPDATE")
        .bind(conv3)
        .execute(&mut *eraser)
        .await
        .unwrap();
    let pool = w.pool.clone();
    let user = w.user;
    let waiting = tokio::spawn(async move {
        let anchor = Anchor::Task(t);
        run_export::reserve(
            &pool,
            &NewExport {
                conversation_id: Some(conv3),
                ..new(Uuid::new_v4(), &anchor, user, 1, "k/wait")
            },
            NO_CAPS,
        )
        .await
        .unwrap()
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !waiting.is_finished(),
        "the reservation waits for the erase"
    );
    sqlx::query("DELETE FROM conversation WHERE id = $1")
        .bind(conv3)
        .execute(&mut *eraser)
        .await
        .unwrap();
    eraser.commit().await.unwrap();
    assert_eq!(waiting.await.unwrap(), Reserved::AnchorGone);
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM run_export")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(rows, 0);
}

#[tokio::test]
async fn reserve_refuses_a_task_of_another_principal() {
    let w = world().await;
    let bob = insert_user(&w.pool, "bob", None, "active").await;
    let t = task(&w, "capability", "echo", bob).await;
    let got = run_export::reserve(
        &w.pool,
        &new(Uuid::new_v4(), &Anchor::Task(t), w.user, 1, "k/1"),
        NO_CAPS,
    )
    .await
    .unwrap();
    assert_eq!(got, Reserved::AnchorGone);
}

#[tokio::test]
async fn each_cap_refuses_and_counts_uploading_and_ready() {
    let w = world().await;
    let bob = insert_user(&w.pool, "bob", None, "active").await;
    let (a, b) = (Anchor::Turn("turn-a".into()), Anchor::Turn("turn-b".into()));
    let try_it = |anchor: Anchor, principal: Uuid, size: i64, caps: ExportCaps| {
        let pool = w.pool.clone();
        async move {
            let id = Uuid::new_v4();
            let key = format!("k/{id}");
            run_export::reserve(&pool, &new(id, &anchor, principal, size, &key), caps)
                .await
                .unwrap()
        }
    };
    // Anchor bytes: an uploading row and a ready row both count; an erasing row does not.
    let first = ready(&w, &a, 600).await;
    reserve_ok(&w, &a, 300).await;
    let caps = ExportCaps {
        anchor_bytes: 1000,
        principal_bytes: 0,
        total_bytes: 0,
    };
    assert_eq!(
        try_it(a.clone(), w.user, 101, caps).await,
        Reserved::AnchorFull
    );
    assert!(matches!(
        try_it(a.clone(), w.user, 100, caps).await,
        Reserved::Ok { .. }
    ));
    assert!(run_export::mark_erasing(&w.pool, first).await.unwrap());
    assert!(
        matches!(
            try_it(a.clone(), w.user, 600, caps).await,
            Reserved::Ok { .. }
        ),
        "an erasing row is not counted"
    );
    // Principal bytes span anchors; another principal is not counted; 0 = no limit.
    let c = ExportCaps {
        anchor_bytes: 1 << 40,
        principal_bytes: 5000,
        total_bytes: 0,
    };
    let used: i64 = sqlx::query_scalar(
        "SELECT sum(size)::bigint FROM run_export WHERE principal = $1 AND state <> 'erasing'",
    )
    .bind(w.user)
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(
        try_it(b.clone(), w.user, 5000 - used + 1, c).await,
        Reserved::PrincipalFull
    );
    assert!(matches!(
        try_it(b.clone(), bob, 5000, c).await,
        Reserved::Ok { .. }
    ));
    assert!(matches!(
        try_it(b.clone(), w.user, 5000 - used, c).await,
        Reserved::Ok { .. }
    ));
    // Total bytes span principals.
    let total: i64 =
        sqlx::query_scalar("SELECT sum(size)::bigint FROM run_export WHERE state <> 'erasing'")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    let c = ExportCaps {
        anchor_bytes: 1 << 40,
        principal_bytes: 0,
        total_bytes: total + 10,
    };
    assert_eq!(try_it(b.clone(), bob, 11, c).await, Reserved::TotalFull);
    assert!(matches!(
        try_it(b.clone(), bob, 10, c).await,
        Reserved::Ok { .. }
    ));
}

#[tokio::test]
async fn the_anchor_file_limit_is_a_thousand() {
    let w = world().await;
    let anchor = Anchor::Turn("turn-many".into());
    sqlx::query(
        "INSERT INTO run_export (id, anchor_turn, principal, sandbox, path, size, object_key, state) \
         SELECT gen_random_uuid(), 'turn-many', $1, 'box', 'f', 0, 'bulk/' || g, 'uploading' FROM generate_series(1, $2) g",
    )
    .bind(w.user)
    .bind(ANCHOR_MAX_FILES as i32 - 1)
    .execute(&w.pool)
    .await
    .unwrap();
    reserve_ok(&w, &anchor, 0).await;
    let got = run_export::reserve(
        &w.pool,
        &new(Uuid::new_v4(), &anchor, w.user, 0, "k/over"),
        NO_CAPS,
    )
    .await
    .unwrap();
    assert_eq!(got, Reserved::AnchorFull);
}

#[tokio::test]
async fn two_concurrent_reservations_never_exceed_the_anchor_cap() {
    let w = world().await;
    let anchor = Anchor::Turn("turn-race".into());
    let caps = ExportCaps {
        anchor_bytes: 1000,
        principal_bytes: 0,
        total_bytes: 0,
    };
    let (ia, ib) = (Uuid::new_v4(), Uuid::new_v4());
    let (ka, kb) = (format!("k/{ia}"), format!("k/{ib}"));
    let (na, nb) = (
        new(ia, &anchor, w.user, 600, &ka),
        new(ib, &anchor, w.user, 600, &kb),
    );
    let (a, b) = tokio::join!(
        run_export::reserve(&w.pool, &na, caps),
        run_export::reserve(&w.pool, &nb, caps)
    );
    let oks = [a.unwrap(), b.unwrap()]
        .iter()
        .filter(|r| matches!(r, Reserved::Ok { .. }))
        .count();
    assert_eq!(oks, 1);
}

#[tokio::test]
async fn commit_only_from_uploading() {
    let w = world().await;
    let anchor = Anchor::Turn("turn-c".into());
    let id = reserve_ok(&w, &anchor, 5).await;
    assert!(run_export::set_upload_id(&w.pool, id, "up-1")
        .await
        .unwrap());
    assert!(run_export::commit(&w.pool, id, &[1u8; 32]).await.unwrap());
    let row = run_export::get(&w.pool, id, RETAIN).await.unwrap().unwrap();
    assert_eq!(
        (
            row.state.as_str(),
            row.sha256.as_deref(),
            row.upload_id.as_deref()
        ),
        ("ready", Some(&[1u8; 32][..]), Some("up-1"))
    );
    assert!(row.committed_at.is_some());
    assert!(
        !run_export::commit(&w.pool, id, &[2u8; 32]).await.unwrap(),
        "not twice"
    );
    assert!(
        !run_export::set_upload_id(&w.pool, id, "up-2")
            .await
            .unwrap(),
        "not after commit"
    );
    assert!(
        !run_export::discard_uploading(&w.pool, id).await.unwrap(),
        "a ready row is not discarded"
    );
    let erased = reserve_ok(&w, &anchor, 5).await;
    assert!(run_export::mark_erasing(&w.pool, erased).await.unwrap());
    assert!(!run_export::commit(&w.pool, erased, &[1u8; 32])
        .await
        .unwrap());
    let gone = reserve_ok(&w, &anchor, 5).await;
    assert!(run_export::discard_uploading(&w.pool, gone).await.unwrap());
    assert!(run_export::get(&w.pool, gone, RETAIN)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn list_orders_filters_and_pages() {
    let w = world().await;
    let bob = insert_user(&w.pool, "bob", None, "active").await;
    let t = task(&w, "capability", "echo", w.user).await;
    let r = run(&w, None, "running").await;
    let (at, ar, au) = (
        Anchor::Task(t),
        Anchor::Run(r),
        Anchor::Turn("turn-l".into()),
    );
    let mut ids = Vec::new();
    for (i, anchor) in [&at, &ar, &au, &at].into_iter().enumerate() {
        let id = Uuid::new_v4();
        let key = format!("k/{id}");
        let n = NewExport {
            run_id: (i == 0).then_some(r),
            ..new(id, anchor, w.user, 1, &key)
        };
        run_export::reserve(&w.pool, &n, NO_CAPS).await.unwrap();
        assert!(run_export::commit(&w.pool, id, &[0u8; 32]).await.unwrap());
        // Distinct creation times, so the order is not a tie-break on the id.
        sqlx::query(
            "UPDATE run_export SET created_at = now() - make_interval(secs => $2) WHERE id = $1",
        )
        .bind(id)
        .bind((10 - i) as f64)
        .execute(&w.pool)
        .await
        .unwrap();
        ids.push(id);
    }
    let other = Uuid::new_v4();
    run_export::reserve(
        &w.pool,
        &new(other, &Anchor::Turn("turn-b".into()), bob, 1, "k/bob"),
        NO_CAPS,
    )
    .await
    .unwrap();
    let all = ListFilter {
        principal: Some(w.user),
        anchor: None,
        capability: None,
        run: None,
        states: READY,
    };
    let got = |f: &ListFilter, o, after, limit| {
        let pool = w.pool.clone();
        let f = ListFilter {
            principal: f.principal,
            anchor: f.anchor.clone(),
            capability: f.capability.clone(),
            run: f.run,
            states: f.states,
        };
        async move {
            run_export::list(&pool, &f, o, after, limit, RETAIN)
                .await
                .unwrap()
                .into_iter()
                .map(|r| r.id)
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(got(&all, Order::OldestFirst, None, 100).await, ids);
    let mut newest = ids.clone();
    newest.reverse();
    assert_eq!(got(&all, Order::NewestFirst, None, 100).await, newest);
    // Keyset paging in both orders.
    let first = run_export::list(&w.pool, &all, Order::OldestFirst, None, 2, RETAIN)
        .await
        .unwrap();
    assert_eq!(first.iter().map(|r| r.id).collect::<Vec<_>>(), ids[..2]);
    let after: (DateTime<Utc>, Uuid) = (first[1].created_at, first[1].id);
    assert_eq!(
        got(&all, Order::OldestFirst, Some(after), 100).await,
        ids[2..]
    );
    let top = run_export::list(&w.pool, &all, Order::NewestFirst, None, 1, RETAIN)
        .await
        .unwrap();
    assert_eq!(
        got(
            &all,
            Order::NewestFirst,
            Some((top[0].created_at, top[0].id)),
            100
        )
        .await,
        newest[1..]
    );
    // Filters.
    let by = |f: ListFilter| got_filter(&w.pool, f);
    assert_eq!(
        by(ListFilter {
            anchor: Some(at.clone()),
            ..filter_of(&all)
        })
        .await,
        [ids[0], ids[3]]
    );
    assert_eq!(
        by(ListFilter {
            anchor: Some(au.clone()),
            ..filter_of(&all)
        })
        .await,
        [ids[2]]
    );
    assert_eq!(
        by(ListFilter {
            run: Some(r),
            ..filter_of(&all)
        })
        .await,
        [ids[0]]
    );
    assert_eq!(
        by(ListFilter {
            capability: Some("echo".into()),
            ..filter_of(&all)
        })
        .await,
        [ids[0], ids[3]]
    );
    assert_eq!(
        by(ListFilter {
            principal: Some(bob),
            states: States::Only(&["uploading"]),
            ..filter_of(&all)
        })
        .await,
        [other]
    );
    assert_eq!(
        by(ListFilter {
            principal: Some(bob),
            states: READY,
            ..filter_of(&all)
        })
        .await,
        Vec::<Uuid>::new()
    );
    assert_eq!(
        by(ListFilter {
            principal: None,
            states: States::All,
            ..filter_of(&all)
        })
        .await
        .len(),
        5,
        "no principal and no state filter lists everything"
    );
}

fn filter_of(f: &ListFilter) -> ListFilter {
    ListFilter {
        principal: f.principal,
        anchor: f.anchor.clone(),
        capability: f.capability.clone(),
        run: f.run,
        states: f.states,
    }
}

async fn got_filter(pool: &PgPool, f: ListFilter) -> Vec<Uuid> {
    run_export::list(pool, &f, Order::OldestFirst, None, 100, RETAIN)
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.id)
        .collect()
}

#[tokio::test]
async fn expires_at_follows_the_anchor_end() {
    let w = world().await;
    let t = task(&w, "capability", "echo", w.user).await;
    let id = ready(&w, &Anchor::Task(t), 1).await;
    let get = |id| run_export::get(&w.pool, id, RETAIN);
    assert_eq!(
        get(id).await.unwrap().unwrap().expires_at,
        None,
        "a running anchor has no expiry"
    );
    end_task(&w, t, 100).await;
    let ended: DateTime<Utc> = sqlx::query_scalar("SELECT ended_at FROM task WHERE id = $1")
        .bind(t)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        get(id).await.unwrap().unwrap().expires_at,
        Some(ended + chrono::Duration::seconds(3600))
    );
    // A run anchor follows agent_run.ended_at.
    let r = run(&w, None, "running").await;
    let rid = ready(&w, &Anchor::Run(r), 1).await;
    assert_eq!(get(rid).await.unwrap().unwrap().expires_at, None);
    end_run(&w, r, 50).await;
    let ended: DateTime<Utc> = sqlx::query_scalar("SELECT ended_at FROM agent_run WHERE id = $1")
        .bind(r)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        get(rid).await.unwrap().unwrap().expires_at,
        Some(ended + chrono::Duration::seconds(3600))
    );
    // A turn anchor starts at commit; an uploading row has none.
    let up = reserve_ok(&w, &Anchor::Turn("turn-e".into()), 1).await;
    assert_eq!(get(up).await.unwrap().unwrap().expires_at, None);
    assert!(run_export::commit(&w.pool, up, &[0u8; 32]).await.unwrap());
    let row = get(up).await.unwrap().unwrap();
    assert_eq!(
        row.expires_at,
        Some(row.committed_at.unwrap() + chrono::Duration::seconds(3600))
    );
}

#[tokio::test]
async fn expire_marks_only_past_retention() {
    let w = world().await;
    let (old, fresh, live) = (
        task(&w, "capability", "echo", w.user).await,
        task(&w, "capability", "echo", w.user).await,
        task(&w, "capability", "echo", w.user).await,
    );
    let (a, b, c) = (
        ready(&w, &Anchor::Task(old), 1).await,
        ready(&w, &Anchor::Task(fresh), 1).await,
        ready(&w, &Anchor::Task(live), 1).await,
    );
    let uploading = reserve_ok(&w, &Anchor::Task(old), 1).await;
    end_task(&w, old, 7200).await;
    end_task(&w, fresh, 60).await;
    // An old turn export.
    let turn = ready(&w, &Anchor::Turn("turn-x".into()), 1).await;
    sqlx::query("UPDATE run_export SET committed_at = now() - interval '2 hours' WHERE id = $1")
        .bind(turn)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        run_export::expire(&w.pool, RETAIN, 1).await.unwrap(),
        1,
        "the limit bounds a pass"
    );
    assert_eq!(run_export::expire(&w.pool, RETAIN, 100).await.unwrap(), 1);
    assert_eq!(run_export::expire(&w.pool, RETAIN, 100).await.unwrap(), 0);
    for id in [a, turn] {
        assert_eq!(
            state_and_path(&w, id).await,
            ("erasing".into(), "[expired]".into())
        );
    }
    for id in [b, c] {
        assert_eq!(
            state_and_path(&w, id).await,
            ("ready".into(), "a.txt".into())
        );
    }
    assert_eq!(
        state_and_path(&w, uploading).await.0,
        "uploading",
        "only ready rows expire"
    );
}

#[tokio::test]
async fn stale_uploading_and_erasing_batches_respect_limit_and_age() {
    let w = world().await;
    let anchor = Anchor::Turn("turn-s".into());
    let (old1, old2, young) = (
        reserve_ok(&w, &anchor, 1).await,
        reserve_ok(&w, &anchor, 1).await,
        reserve_ok(&w, &anchor, 1).await,
    );
    for (id, mins) in [(old1, 40), (old2, 30)] {
        sqlx::query(
            "UPDATE run_export SET created_at = now() - make_interval(mins => $2) WHERE id = $1",
        )
        .bind(id)
        .bind(mins)
        .execute(&w.pool)
        .await
        .unwrap();
    }
    let stale = run_export::stale_uploading(&w.pool, Duration::from_secs(900), 10)
        .await
        .unwrap();
    assert_eq!(
        stale.iter().map(|r| r.id).collect::<Vec<_>>(),
        [old1, old2],
        "oldest first, the young one is left"
    );
    assert!(stale.iter().all(|r| r.expires_at.is_none()));
    assert_eq!(
        run_export::stale_uploading(&w.pool, Duration::from_secs(900), 1)
            .await
            .unwrap()
            .len(),
        1
    );
    let _ = young;
    let mut gone = Vec::new();
    for _ in 0..3 {
        let id = ready(&w, &anchor, 1).await;
        assert!(run_export::mark_erasing(&w.pool, id).await.unwrap());
        gone.push(id);
    }
    let batch = run_export::erasing(&w.pool, 2).await.unwrap();
    assert_eq!(batch.len(), 2);
    assert!(batch
        .iter()
        .all(|r| r.state == "erasing" && r.path == "[erased]"));
    assert!(
        !run_export::delete_row(&w.pool, batch[0].id, "ready")
            .await
            .unwrap(),
        "the state guards the delete"
    );
    assert!(run_export::delete_row(&w.pool, batch[0].id, "erasing")
        .await
        .unwrap());
    assert!(!run_export::delete_row(&w.pool, batch[0].id, "erasing")
        .await
        .unwrap());
    assert_eq!(run_export::erasing(&w.pool, 100).await.unwrap().len(), 2);
    assert_eq!(run_export::row_count(&w.pool).await.unwrap(), 5);
    // 3 uploading (old1, old2, young) + 0 ready: the erasing rows are not stored bytes.
    assert_eq!(run_export::stored_totals(&w.pool).await.unwrap(), (3, 3));
}

#[tokio::test]
async fn mark_erasing_owned_needs_anchor_and_capability() {
    let w = world().await;
    let t = task(&w, "capability", "echo", w.user).await;
    let other = task(&w, "capability", "echo", w.user).await;
    let id = ready(&w, &Anchor::Task(t), 1).await;
    assert!(
        !run_export::mark_erasing_owned(&w.pool, id, &Anchor::Task(other), "echo")
            .await
            .unwrap(),
        "another anchor"
    );
    assert!(
        !run_export::mark_erasing_owned(&w.pool, id, &Anchor::Task(t), "other-cap")
            .await
            .unwrap(),
        "another capability"
    );
    assert_eq!(state_and_path(&w, id).await.0, "ready");
    assert!(
        run_export::mark_erasing_owned(&w.pool, id, &Anchor::Task(t), "echo")
            .await
            .unwrap()
    );
    assert_eq!(
        state_and_path(&w, id).await,
        ("erasing".into(), "[erased]".into())
    );
    assert!(
        run_export::mark_erasing_owned(&w.pool, id, &Anchor::Task(t), "echo")
            .await
            .unwrap(),
        "already erasing counts"
    );
    let up = reserve_ok(&w, &Anchor::Task(t), 1).await;
    assert!(
        !run_export::mark_erasing_owned(&w.pool, up, &Anchor::Task(t), "echo")
            .await
            .unwrap(),
        "an uploading row is not the owner's to delete"
    );
    assert!(
        !run_export::mark_erasing_owned(&w.pool, Uuid::new_v4(), &Anchor::Task(t), "echo")
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn erase_principal_and_conversation_mark_and_scrub() {
    let w = world().await;
    let bob = insert_user(&w.pool, "bob", None, "active").await;
    let conv2 = load_or_create_conversation(&w.pool, "chan-1", "c2")
        .await
        .unwrap()
        .0;
    let mine = ready(&w, &Anchor::Turn("t1".into()), 1).await;
    let in_conv2 = Uuid::new_v4();
    run_export::reserve(
        &w.pool,
        &NewExport {
            conversation_id: Some(conv2),
            ..new(in_conv2, &Anchor::Turn("t2".into()), w.user, 1, "k/c2")
        },
        NO_CAPS,
    )
    .await
    .unwrap();
    let bobs = Uuid::new_v4();
    run_export::reserve(
        &w.pool,
        &new(bobs, &Anchor::Turn("t3".into()), bob, 1, "k/bob"),
        NO_CAPS,
    )
    .await
    .unwrap();
    let mut tx = w.pool.begin().await.unwrap();
    assert_eq!(
        run_export::erase_conversation(&mut tx, conv2)
            .await
            .unwrap(),
        1
    );
    tx.commit().await.unwrap();
    assert_eq!(
        state_and_path(&w, in_conv2).await,
        ("erasing".into(), "[erased]".into())
    );
    assert_eq!(state_and_path(&w, mine).await.0, "ready");
    let mut tx = w.pool.begin().await.unwrap();
    assert_eq!(
        run_export::erase_principal(&mut tx, w.user).await.unwrap(),
        1,
        "the already erasing row is not counted again"
    );
    tx.commit().await.unwrap();
    assert_eq!(
        state_and_path(&w, mine).await,
        ("erasing".into(), "[erased]".into())
    );
    assert_eq!(state_and_path(&w, bobs).await.0, "uploading");
}

#[tokio::test]
async fn erase_runs_marks_run_anchors_and_listed_conversations() {
    let w = world().await;
    let conv2 = load_or_create_conversation(&w.pool, "chan-1", "c2")
        .await
        .unwrap()
        .0;
    let (r1, r2) = (
        run(&w, None, "running").await,
        run(&w, None, "running").await,
    );
    let a = ready(&w, &Anchor::Run(r1), 1).await;
    let kept = ready(&w, &Anchor::Run(r2), 1).await;
    let in_conv = Uuid::new_v4();
    run_export::reserve(
        &w.pool,
        &NewExport {
            conversation_id: Some(conv2),
            ..new(in_conv, &Anchor::Turn("t".into()), w.user, 1, "k/conv")
        },
        NO_CAPS,
    )
    .await
    .unwrap();
    let mut tx = w.pool.begin().await.unwrap();
    assert_eq!(
        run_export::erase_runs(&mut tx, &[r1], &[conv2])
            .await
            .unwrap(),
        2
    );
    assert_eq!(run_export::erase_runs(&mut tx, &[], &[]).await.unwrap(), 0);
    tx.commit().await.unwrap();
    assert_eq!(
        state_and_path(&w, a).await,
        ("erasing".into(), "[erased]".into())
    );
    assert_eq!(state_and_path(&w, in_conv).await.0, "erasing");
    assert_eq!(state_and_path(&w, kept).await.0, "ready");
}

async fn backoff(w: &World, id: Uuid) -> (Option<DateTime<Utc>>, i32) {
    sqlx::query_as("SELECT sweep_after, sweep_attempts FROM run_export WHERE id = $1")
        .bind(id)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn marking_a_row_erasing_clears_the_sweep_backoff() {
    let w = world().await;
    let t = task(&w, "capability", "echo", w.user).await;
    let anchor = Anchor::Task(t);
    let by_id = reserve_ok(&w, &anchor, 1).await;
    let owned = ready(&w, &anchor, 1).await;
    let by_erase = reserve_ok(&w, &anchor, 1).await;
    for id in [by_id, owned, by_erase] {
        // A ready row has no backoff of its own; the commit kept whatever the uploading row had.
        sqlx::query("UPDATE run_export SET sweep_attempts = 3, sweep_after = now() + interval '1 hour' WHERE id = $1")
            .bind(id)
            .execute(&w.pool)
            .await
            .unwrap();
    }
    run_export::note_sweep_failure(&w.pool, by_id, "uploading")
        .await
        .unwrap();
    assert_eq!(backoff(&w, by_id).await.1, 4);
    assert!(run_export::mark_erasing(&w.pool, by_id).await.unwrap());
    assert!(
        run_export::mark_erasing_owned(&w.pool, owned, &anchor, "echo")
            .await
            .unwrap()
    );
    let mut tx = w.pool.begin().await.unwrap();
    run_export::erase_principal(&mut tx, w.user).await.unwrap();
    tx.commit().await.unwrap();
    for id in [by_id, owned, by_erase] {
        assert_eq!(state_and_path(&w, id).await.0, "erasing");
        assert_eq!(backoff(&w, id).await, (None, 0), "{id}");
    }
    let next = run_export::erasing(&w.pool, 10).await.unwrap();
    assert_eq!(next.len(), 3, "the sweep takes them at once");
}

#[test]
fn anchor_kinds_and_serialisation() {
    let id = Uuid::nil();
    assert_eq!(
        (
            Anchor::Task(id).kind(),
            Anchor::Run(id).kind(),
            Anchor::Turn("x".into()).kind()
        ),
        ("task", "run", "turn")
    );
    assert_eq!(
        serde_json::to_value(Anchor::Task(id)).unwrap(),
        serde_json::json!({"task": id})
    );
    assert_eq!(
        serde_json::to_value(Anchor::Run(id)).unwrap(),
        serde_json::json!({"run": id})
    );
    assert_eq!(
        serde_json::to_value(Anchor::Turn("t-1".into())).unwrap(),
        serde_json::json!({"turn": "t-1"})
    );
}

/// `text` without its top-level unit-test modules: a `#[cfg(test)]` line at column 0 followed by a `mod` line, up to and including
/// the next line that is `}` at column 0. An inline `#[cfg(test)]` item is kept.
fn without_test_modules(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = Vec::with_capacity(lines.len());
    let mut i = 0;
    while i < lines.len() {
        if lines[i] == "#[cfg(test)]"
            && lines
                .get(i + 1)
                .is_some_and(|l| l.starts_with("mod ") || l.starts_with("pub mod "))
        {
            i += 2;
            while i < lines.len() && lines[i] != "}" {
                i += 1;
            }
            i += 1;
            continue;
        }
        out.push(lines[i]);
        i += 1;
    }
    out.join("\n")
}

/// The name of the function whose body holds byte offset `at` of `src` (the nearest `fn name` before it).
fn enclosing_fn(src: &str, at: usize) -> String {
    let head = &src[..at];
    let i = head.rfind("fn ").map_or(0, |i| i + 3);
    head[i..]
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect()
}

/// Every statement that deletes `agent_run` or `conversation` rows must sit in a file that marks the exports of what it deletes
/// (docs/specs/2026-12-30-v2-run-file-export.md 8.10), so a new deletion path cannot silently orphan bucket objects.
#[test]
fn every_run_and_conversation_delete_marks_exports() {
    // (file, function, reason) of deletes that need no marking.
    const EXEMPT: &[(&str, &str, &str)] = &[(
        "conversation.rs",
        "delete_orphan",
        "a conversation with no run and no running task never ran a call, so it has no exports",
    )];
    let mut files = Vec::new();
    collect(
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut files,
    );
    let mut checked = 0;
    for path in files {
        let src = without_test_modules(&std::fs::read_to_string(&path).unwrap());
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        for needle in ["DELETE FROM agent_run ", "DELETE FROM conversation "] {
            for (at, _) in src.match_indices(needle) {
                checked += 1;
                let func = enclosing_fn(&src, at);
                let exempt = EXEMPT.iter().any(|(f, g, _)| *f == name && *g == func);
                assert!(
                    exempt || src.contains("run_export::"),
                    "{name} ({func}) deletes with `{}` but never calls run_export:: to mark the exports",
                    needle.trim()
                );
            }
        }
    }
    assert!(
        checked >= 5,
        "the scan found {checked} delete statements; did the paths change?"
    );
}

fn collect(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            collect(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

#[tokio::test]
async fn reserve_refuses_an_erased_or_unknown_principal_for_every_anchor_kind() {
    let w = world().await;
    let t = task(&w, "capability", "echo", w.user).await;
    let r = run(&w, None, "running").await;
    let anchors = [
        Anchor::Turn("turn-erased".into()),
        Anchor::Task(t),
        Anchor::Run(r),
    ];
    for (i, anchor) in anchors.iter().enumerate() {
        let key = format!("k/before-{i}");
        let got = run_export::reserve(
            &w.pool,
            &new(Uuid::new_v4(), anchor, w.user, 1, &key),
            NO_CAPS,
        )
        .await
        .unwrap();
        assert!(matches!(got, Reserved::Ok { .. }), "{got:?}");
    }
    let admin = insert_user(&w.pool, "admin", None, "active").await;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(w.user)
        .execute(&w.pool)
        .await
        .unwrap();
    kubeclaw_store::principal_erase::erase_principal_rows(
        &w.pool,
        w.user,
        kubeclaw_store::PrincipalId(admin),
        "admin",
    )
    .await
    .unwrap();
    for (i, anchor) in anchors.iter().enumerate() {
        let key = format!("k/after-{i}");
        let got = run_export::reserve(
            &w.pool,
            &new(Uuid::new_v4(), anchor, w.user, 1, &key),
            NO_CAPS,
        )
        .await
        .unwrap();
        assert_eq!(got, Reserved::AnchorGone, "{anchor:?}");
    }
    let stranger = Anchor::Turn("turn-stranger".into());
    let got = run_export::reserve(
        &w.pool,
        &new(Uuid::new_v4(), &stranger, Uuid::new_v4(), 1, "k/stranger"),
        NO_CAPS,
    )
    .await
    .unwrap();
    assert_eq!(got, Reserved::AnchorGone, "an unknown principal");
    let live: i64 = sqlx::query_scalar("SELECT count(*) FROM run_export WHERE state <> 'erasing'")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(live, 0, "nothing survives the erase");
}

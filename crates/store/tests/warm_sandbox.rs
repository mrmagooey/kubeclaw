//! Migration 0083 `warm_sandbox` / `warm_sandbox_scope` and `kubeclaw_store::warm_sandbox`
//! (docs/specs/2026-11-26-v2-warm-sandboxes.md W5, W6, W8).

use kubeclaw_store::warm_sandbox::{
    self as warm, CapKind, Caps, Claim, NewWarm, StartError, Stopped, WarmRow,
};
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

const LEASE: Duration = Duration::from_secs(60);
const LIFE: Duration = Duration::from_secs(3600);
const CAPS: Caps = Caps {
    per_principal: 10,
    task_per_principal: 10,
    total: 50,
};
const TWO: Caps = Caps {
    per_principal: 2,
    task_per_principal: 2,
    total: 50,
};

struct World {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    user: Uuid,
    me: Uuid,
}

async fn world() -> World {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "c1", "none").await;
    let user = insert_user(&pool, "alice", None, "active").await;
    World {
        pool,
        _g: g,
        user,
        me: Uuid::new_v4(),
    }
}

/// A conversation row with this id (start_row refuses an unknown conversation).
async fn ensure_conv(pool: &PgPool, id: Uuid) {
    sqlx::query(
        "INSERT INTO conversation (id, channel_instance_id, conversation_ref) VALUES ($1, 'c1', $1::text) ON CONFLICT DO NOTHING",
    )
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
}

fn stopped(id: Uuid, reason: &str) -> Stopped {
    Stopped {
        id,
        sandbox: "box".into(),
        reason: reason.into(),
    }
}

async fn backdate_lease(pool: &PgPool, id: Uuid) {
    sqlx::query("UPDATE warm_sandbox SET lease_until = now() - interval '1 second' WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
}

async fn start_with(
    w: &World,
    sandbox: &str,
    principal: Uuid,
    conv: Uuid,
    caps: Caps,
) -> Result<WarmRow, StartError> {
    ensure_conv(&w.pool, conv).await;
    let id = Uuid::new_v4();
    let pod = format!("warm-{id}");
    warm::start_row(
        &w.pool,
        &NewWarm {
            id,
            sandbox,
            principal,
            conversation_id: conv,
            task_id: None,
            pod_name: &pod,
            fingerprint: "fp1",
            lifetime: LIFE,
        },
        caps,
        w.me,
        LEASE,
    )
    .await
}

async fn start(w: &World, conv: Uuid) -> WarmRow {
    start_with(w, "box", w.user, conv, CAPS).await.unwrap()
}

async fn ready(w: &World, conv: Uuid) -> WarmRow {
    let r = start(w, conv).await;
    assert!(warm::mark_busy(&w.pool, r.id, w.me, LEASE).await.unwrap());
    assert!(warm::release(&w.pool, r.id, w.me, None).await.unwrap());
    r
}

async fn claim(w: &World, conv: Uuid) -> Claim {
    warm::claim(&w.pool, "box", w.user, conv, None, "fp1", w.me, LEASE)
        .await
        .unwrap()
}

#[tokio::test]
async fn start_inserts_a_starting_row_with_owner_lease_and_generation_one() {
    let w = world().await;
    let conv = Uuid::new_v4();
    let r = start(&w, conv).await;
    assert_eq!(
        (r.state.as_str(), r.generation, r.owner_instance),
        ("starting", 1, Some(w.me))
    );
    assert!(r.lease_until.unwrap() > chrono::Utc::now());
    assert!(r.expires_at > chrono::Utc::now() + chrono::Duration::seconds(3500));
    assert!(r.approved_commands.is_empty());
    // a second live row for the scope is refused (not a cap error)
    assert!(matches!(
        start_with(&w, "box", w.user, conv, CAPS).await,
        Err(StartError::Exists)
    ));
    // the failed attempt did not bump the generation
    let g: i32 =
        sqlx::query_scalar("SELECT generation FROM warm_sandbox_scope WHERE conversation_id = $1")
            .bind(conv)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(g, 1);
}

#[tokio::test]
async fn caps_count_every_row_including_stopping() {
    let w = world().await;
    let (a, b, c) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let r1 = start(&w, a).await;
    start(&w, b).await;
    assert!(matches!(
        start_with(&w, "box", w.user, c, TWO).await,
        Err(StartError::CapExceeded(CapKind::PerPrincipal))
    ));
    // a stopping row still counts
    assert!(warm::mark_stopping(&w.pool, r1.id, "idle").await.unwrap());
    assert!(matches!(
        start_with(&w, "box", w.user, c, TWO).await,
        Err(StartError::CapExceeded(CapKind::PerPrincipal))
    ));
    // deleted once the pod is gone: room again
    assert!(warm::delete_row(&w.pool, r1.id).await.unwrap());
    start(&w, c).await;
    // the total cap, across principals
    let other = insert_user(&w.pool, "bob", None, "active").await;
    let total = Caps {
        per_principal: 10,
        task_per_principal: 10,
        total: 2,
    };
    assert!(matches!(
        start_with(&w, "box", other, Uuid::new_v4(), total).await,
        Err(StartError::CapExceeded(CapKind::Total))
    ));
    assert!(start_with(
        &w,
        "box",
        other,
        Uuid::new_v4(),
        Caps {
            per_principal: 10,
            task_per_principal: 10,
            total: 3
        }
    )
    .await
    .is_ok());
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_starts_cannot_exceed_the_caps() {
    let (pool, _g) = kubeclaw_test_support::fresh_db_with(
        sqlx::postgres::PgPoolOptions::new().max_connections(32),
    )
    .await;
    insert_channel(&pool, "c1", "none").await;
    let user = insert_user(&pool, "alice", None, "active").await;
    let mut tasks = Vec::new();
    for _ in 0..24 {
        let pool = pool.clone();
        tasks.push(tokio::spawn(async move {
            let id = Uuid::new_v4();
            let conv = Uuid::new_v4();
            ensure_conv(&pool, conv).await;
            let pod = format!("warm-{id}");
            warm::start_row(
                &pool,
                &NewWarm {
                    id,
                    sandbox: "box",
                    principal: user,
                    conversation_id: conv,
                    task_id: None,
                    pod_name: &pod,
                    fingerprint: "f",
                    lifetime: LIFE,
                },
                Caps {
                    per_principal: 3,
                    task_per_principal: 3,
                    total: 50,
                },
                Uuid::new_v4(),
                LEASE,
            )
            .await
        }));
    }
    let mut ok = 0;
    for t in tasks {
        match t.await.unwrap() {
            Ok(_) => ok += 1,
            Err(StartError::CapExceeded(CapKind::PerPrincipal)) => {}
            Err(e) => panic!("{e}"),
        }
    }
    assert_eq!(ok, 3);
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM warm_sandbox")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 3);

    // the total cap under contention, across principals
    let mut tasks = Vec::new();
    for i in 0..20 {
        let pool = pool.clone();
        let p = insert_user(&pool, &format!("u{i}"), None, "active").await;
        tasks.push(tokio::spawn(async move {
            let id = Uuid::new_v4();
            let conv = Uuid::new_v4();
            ensure_conv(&pool, conv).await;
            let pod = format!("warm-{id}");
            warm::start_row(
                &pool,
                &NewWarm {
                    id,
                    sandbox: "box",
                    principal: p,
                    conversation_id: conv,
                    task_id: None,
                    pod_name: &pod,
                    fingerprint: "f",
                    lifetime: LIFE,
                },
                Caps {
                    per_principal: 10,
                    task_per_principal: 10,
                    total: 8,
                },
                Uuid::new_v4(),
                LEASE,
            )
            .await
        }));
    }
    for t in tasks {
        let _ = t.await.unwrap();
    }
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM warm_sandbox")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 8);
}

#[tokio::test]
async fn generation_survives_row_deletion() {
    let w = world().await;
    let conv = Uuid::new_v4();
    let r1 = start(&w, conv).await;
    assert_eq!(r1.generation, 1);
    assert!(warm::mark_stopping(&w.pool, r1.id, "idle").await.unwrap());
    // a stopping row does not block a replacement; the generation bumps
    let r2 = start(&w, conv).await;
    assert_eq!(r2.generation, 2);
    assert!(warm::delete_row(&w.pool, r1.id).await.unwrap());
    assert!(warm::mark_stopping(&w.pool, r2.id, "idle").await.unwrap());
    assert!(warm::delete_row(&w.pool, r2.id).await.unwrap());
    let r3 = start(&w, conv).await;
    assert_eq!(r3.generation, 3, "the scope row outlived both rows");
    // delete_row only deletes stopping rows
    assert!(!warm::delete_row(&w.pool, r3.id).await.unwrap());
}

#[tokio::test(flavor = "multi_thread")]
async fn claim_flips_ready_to_busy_and_reports_busy_none_and_mismatch() {
    let w = world().await;
    let conv = Uuid::new_v4();
    assert_eq!(claim(&w, conv).await, Claim::None);
    let r = start(&w, conv).await;
    assert!(
        matches!(claim(&w, conv).await, Claim::Busy(b) if b.state == "starting"),
        "a starting row is not claimable"
    );
    assert!(warm::mark_busy(&w.pool, r.id, w.me, LEASE).await.unwrap());
    assert!(
        matches!(claim(&w, conv).await, Claim::Busy(b) if b.state == "busy"),
        "still busy after mark_busy"
    );
    assert!(warm::release(&w.pool, r.id, w.me, None).await.unwrap());
    let mismatch = warm::claim(&w.pool, "box", w.user, conv, None, "other", w.me, LEASE)
        .await
        .unwrap();
    assert!(
        matches!(&mismatch, Claim::Mismatch(m) if m.id == r.id && m.state == "ready"),
        "{mismatch:?}"
    );
    assert_eq!(
        warm::get(&w.pool, r.id).await.unwrap().unwrap().state,
        "ready",
        "a mismatch changes nothing"
    );
    let Claim::Claimed(c) = claim(&w, conv).await else {
        panic!("claimable")
    };
    assert_eq!((c.state.as_str(), c.owner_instance), ("busy", Some(w.me)));
    assert!(c.lease_until.is_some());
    assert!(matches!(claim(&w, conv).await, Claim::Busy(b) if b.state == "busy"));
    // peek is a plain read
    assert_eq!(
        warm::peek(&w.pool, "box", w.user, conv, None)
            .await
            .unwrap()
            .unwrap()
            .id,
        r.id
    );
    assert!(warm::peek(&w.pool, "box", w.user, Uuid::new_v4(), None)
        .await
        .unwrap()
        .is_none());
    // only one of many concurrent claims wins
    let conv2 = Uuid::new_v4();
    ready(&w, conv2).await;
    let mut tasks = Vec::new();
    for _ in 0..8 {
        let pool = w.pool.clone();
        let user = w.user;
        tasks.push(tokio::spawn(async move {
            warm::claim(&pool, "box", user, conv2, None, "fp1", Uuid::new_v4(), LEASE)
                .await
                .unwrap()
        }));
    }
    let mut claimed = 0;
    for t in tasks {
        if matches!(t.await.unwrap(), Claim::Claimed(_)) {
            claimed += 1;
        }
    }
    assert_eq!(claimed, 1);
}

#[tokio::test]
async fn release_returns_to_ready_and_appends_the_approved_command_once() {
    let w = world().await;
    let conv = Uuid::new_v4();
    let r = ready(&w, conv).await;
    let Claim::Claimed(_) = claim(&w, conv).await else {
        panic!()
    };
    assert!(
        !warm::release(&w.pool, r.id, Uuid::new_v4(), None)
            .await
            .unwrap(),
        "another owner cannot release"
    );
    assert!(warm::release(&w.pool, r.id, w.me, Some("/bin/cat"))
        .await
        .unwrap());
    let row = warm::get(&w.pool, r.id).await.unwrap().unwrap();
    assert_eq!(
        (row.state.as_str(), row.owner_instance, row.lease_until),
        ("ready", None, None)
    );
    assert_eq!(row.approved_commands, vec!["/bin/cat"]);
    assert!(
        !warm::release(&w.pool, r.id, w.me, None).await.unwrap(),
        "a ready row is not releasable"
    );
    for (cmd, expect) in [
        (Some("/bin/cat"), vec!["/bin/cat"]),
        (Some("/bin/ls"), vec!["/bin/cat", "/bin/ls"]),
        (None, vec!["/bin/cat", "/bin/ls"]),
    ] {
        let Claim::Claimed(_) = claim(&w, conv).await else {
            panic!()
        };
        assert!(warm::release(&w.pool, r.id, w.me, cmd).await.unwrap());
        assert_eq!(
            warm::get(&w.pool, r.id)
                .await
                .unwrap()
                .unwrap()
                .approved_commands,
            expect
        );
    }
}

#[tokio::test]
async fn heartbeat_and_release_after_mark_stopping_return_false() {
    let w = world().await;
    let conv = Uuid::new_v4();
    let r = start(&w, conv).await;
    assert!(
        warm::heartbeat(&w.pool, r.id, w.me, LEASE).await.unwrap(),
        "starting rows heartbeat"
    );
    assert!(warm::mark_busy(&w.pool, r.id, w.me, LEASE).await.unwrap());
    assert!(warm::release(&w.pool, r.id, w.me, None).await.unwrap());
    assert!(
        !warm::heartbeat(&w.pool, r.id, w.me, LEASE).await.unwrap(),
        "ready rows have no lease"
    );
    let Claim::Claimed(_) = claim(&w, conv).await else {
        panic!()
    };
    assert!(
        warm::heartbeat(&w.pool, r.id, w.me, Duration::from_secs(600))
            .await
            .unwrap()
    );
    assert!(
        !warm::heartbeat(&w.pool, r.id, Uuid::new_v4(), LEASE)
            .await
            .unwrap(),
        "not the owner"
    );
    assert!(warm::mark_stopping(&w.pool, r.id, "erased").await.unwrap());
    assert!(
        !warm::mark_stopping(&w.pool, r.id, "idle").await.unwrap(),
        "already stopping"
    );
    assert!(!warm::heartbeat(&w.pool, r.id, w.me, LEASE).await.unwrap());
    assert!(!warm::release(&w.pool, r.id, w.me, Some("/bin/cat"))
        .await
        .unwrap());
    let row = warm::get(&w.pool, r.id).await.unwrap().unwrap();
    assert_eq!(
        (
            row.state.as_str(),
            row.stop_reason.as_deref(),
            row.owner_instance
        ),
        ("stopping", Some("erased"), None)
    );
    assert!(
        row.approved_commands.is_empty(),
        "a refused release appends nothing"
    );
}

#[tokio::test]
async fn lapsed_leases_stop_starting_and_busy_rows_only() {
    let w = world().await;
    let (a, b, c) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let starting = start(&w, a).await;
    let busy = ready(&w, b).await;
    let Claim::Claimed(_) = claim(&w, b).await else {
        panic!()
    };
    let idle = ready(&w, c).await;
    assert!(
        warm::lapse_leases(&w.pool).await.unwrap().is_empty(),
        "leases are fresh"
    );
    backdate_lease(&w.pool, starting.id).await;
    backdate_lease(&w.pool, busy.id).await;
    assert!(
        warm::heartbeat(&w.pool, busy.id, w.me, LEASE)
            .await
            .unwrap(),
        "a lapsed but unswept row can still be renewed"
    );
    backdate_lease(&w.pool, busy.id).await;
    let mut lapsed = warm::lapse_leases(&w.pool).await.unwrap();
    lapsed.sort_by_key(|s| s.id);
    let mut expect = vec![stopped(starting.id, "lease"), stopped(busy.id, "lease")];
    expect.sort_by_key(|s| s.id);
    assert_eq!(lapsed, expect);
    assert!(
        !warm::heartbeat(&w.pool, busy.id, w.me, LEASE)
            .await
            .unwrap(),
        "false once swept"
    );
    for id in [starting.id, busy.id] {
        let r = warm::get(&w.pool, id).await.unwrap().unwrap();
        assert_eq!(
            (r.state.as_str(), r.stop_reason.as_deref(), r.owner_instance),
            ("stopping", Some("lease"), None)
        );
    }
    assert_eq!(
        warm::get(&w.pool, idle.id).await.unwrap().unwrap().state,
        "ready"
    );
    assert!(
        warm::lapse_leases(&w.pool).await.unwrap().is_empty(),
        "idempotent"
    );
}

#[tokio::test]
async fn sweep_queries() {
    let w = world().await;
    sqlx::query(
        "INSERT INTO sandbox_manifest (name, image, description, commands, network, limits, approval, warm) \
         VALUES ('box', 'i@sha256:' || repeat('a', 64), 'd', '{\"mode\":\"any\"}', 'none', '{}', 'always', '{\"idle_seconds\": 60, \"max_seconds\": 300}')",
    )
    .execute(&w.pool)
    .await
    .unwrap();
    let (a, b, c, d) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    let fresh = ready(&w, a).await;
    let idle = ready(&w, b).await;
    let old = ready(&w, c).await;
    let busy = ready(&w, d).await;
    let Claim::Claimed(_) = claim(&w, d).await else {
        panic!()
    };
    sqlx::query("UPDATE warm_sandbox SET last_used_at = now() - interval '61 seconds' WHERE id = $1 OR id = $2").bind(idle.id).bind(busy.id).execute(&w.pool).await.unwrap();
    sqlx::query("UPDATE warm_sandbox SET expires_at = now() - interval '1 second' WHERE id = $1")
        .bind(old.id)
        .execute(&w.pool)
        .await
        .unwrap();
    let mut swept: Vec<Stopped> = warm::stop_idle_and_expired(&w.pool, LIFE).await.unwrap();
    swept.sort_by_key(|s| s.reason.clone());
    let mut expect = vec![stopped(old.id, "expired"), stopped(idle.id, "idle")];
    expect.sort_by_key(|s| s.reason.clone());
    assert_eq!(swept, expect);
    assert_eq!(
        warm::get(&w.pool, fresh.id).await.unwrap().unwrap().state,
        "ready"
    );
    assert_eq!(
        warm::get(&w.pool, busy.id).await.unwrap().unwrap().state,
        "busy",
        "busy rows are never idle-stopped"
    );
    // a ceiling lower than the row's age stops it as expired
    let n = warm::stop_idle_and_expired(&w.pool, Duration::from_secs(0))
        .await
        .unwrap();
    assert_eq!(n.len(), 1);
    assert_eq!(n, vec![stopped(fresh.id, "expired")]);
    let stopping: Vec<Uuid> = warm::stopping_rows(&w.pool)
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.id)
        .collect();
    assert_eq!(stopping.len(), 3);
    assert_eq!(warm::live_rows(&w.pool).await.unwrap().len(), 1);

    // disabled principal, network none, everything
    let other = insert_user(&w.pool, "bob", None, "active").await;
    let ro = start_with(&w, "box", other, Uuid::new_v4(), CAPS)
        .await
        .unwrap();
    assert!(warm::stop_disabled_principals(&w.pool)
        .await
        .unwrap()
        .is_empty());
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(other)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        warm::stop_disabled_principals(&w.pool).await.unwrap(),
        vec![stopped(ro.id, "principal")]
    );
    assert_eq!(
        warm::get(&w.pool, ro.id)
            .await
            .unwrap()
            .unwrap()
            .stop_reason
            .as_deref(),
        Some("principal")
    );
    let none = warm::stop_all_live(&w.pool, "network", true).await.unwrap();
    assert_eq!(none.len(), 1, "the busy none-mode row");
    let r = start_with(
        &w,
        "gone-manifest",
        w.user,
        Uuid::new_v4(),
        Caps {
            per_principal: 10,
            task_per_principal: 10,
            total: 50,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        warm::stop_all_live(&w.pool, "network", true)
            .await
            .unwrap(),
        vec![Stopped {
            id: r.id,
            sandbox: "gone-manifest".into(),
            reason: "network".into()
        }],
        "a row without a manifest may have been started as none: network matches it"
    );
    assert_eq!(
        warm::stop_all_live(&w.pool, "disabled", false)
            .await
            .unwrap(),
        vec![]
    );
}

#[tokio::test]
async fn erase_conversation_stops_its_rows_and_drops_its_scope() {
    let w = world().await;
    let conv: Uuid = sqlx::query_scalar("INSERT INTO conversation (id, channel_instance_id, conversation_ref) VALUES (gen_random_uuid(), 'c1', 'room') RETURNING id")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    let keep = Uuid::new_v4();
    let kept = ready(&w, keep).await;
    let r = ready(&w, conv).await;
    let Claim::Claimed(_) = claim(&w, conv).await else {
        panic!()
    };

    let counts = kubeclaw_store::conversation::erase(&w.pool, "c1", "room")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(counts.warm_pods, vec![r.pod_name.clone()]);
    let row = warm::get(&w.pool, r.id).await.unwrap().unwrap();
    assert_eq!(
        (
            row.state.as_str(),
            row.stop_reason.as_deref(),
            row.owner_instance
        ),
        ("stopping", Some("erased"), None),
        "the row outlives the conversation"
    );
    assert!(
        !warm::release(&w.pool, r.id, w.me, None).await.unwrap(),
        "a busy call's release finds nothing"
    );
    assert!(!warm::heartbeat(&w.pool, r.id, w.me, LEASE).await.unwrap());
    let scopes: i64 =
        sqlx::query_scalar("SELECT count(*) FROM warm_sandbox_scope WHERE conversation_id = $1")
            .bind(conv)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(scopes, 0);
    assert_eq!(
        warm::get(&w.pool, kept.id).await.unwrap().unwrap().state,
        "ready",
        "other conversations are untouched"
    );
    // the stopping row still counts toward the caps until deleted
    assert!(warm::delete_row(&w.pool, r.id).await.unwrap());
}

#[tokio::test]
async fn erase_principal_stops_all_the_principals_rows() {
    let w = world().await;
    let a = ready(&w, Uuid::new_v4()).await;
    let b = start(&w, Uuid::new_v4()).await;
    let other = insert_user(&w.pool, "bob", None, "active").await;
    let o = start_with(&w, "box", other, Uuid::new_v4(), CAPS)
        .await
        .unwrap();
    let mut tx = w.pool.begin().await.unwrap();
    let mut pods = warm::erase_principal(&mut tx, w.user).await.unwrap();
    tx.commit().await.unwrap();
    pods.sort();
    let mut expect = vec![a.pod_name.clone(), b.pod_name.clone()];
    expect.sort();
    assert_eq!(pods, expect);
    for id in [a.id, b.id] {
        let r = warm::get(&w.pool, id).await.unwrap().unwrap();
        assert_eq!(
            (r.state.as_str(), r.stop_reason.as_deref()),
            ("stopping", Some("erased"))
        );
    }
    assert_eq!(
        warm::get(&w.pool, o.id).await.unwrap().unwrap().state,
        "starting"
    );
    let scopes: i64 =
        sqlx::query_scalar("SELECT count(*) FROM warm_sandbox_scope WHERE principal = $1")
            .bind(w.user)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(scopes, 0);
    // a rolled-back erase changes nothing
    let mut tx = w.pool.begin().await.unwrap();
    warm::erase_principal(&mut tx, other).await.unwrap();
    drop(tx);
    assert_eq!(
        warm::get(&w.pool, o.id).await.unwrap().unwrap().state,
        "starting"
    );
}

#[tokio::test]
async fn stale_scopes_are_dropped_only_without_a_row() {
    let w = world().await;
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    start(&w, a).await; // has a row
    let gone = start(&w, b).await;
    assert!(warm::mark_stopping(&w.pool, gone.id, "idle").await.unwrap());
    assert!(warm::delete_row(&w.pool, gone.id).await.unwrap());
    sqlx::query("UPDATE warm_sandbox_scope SET touched_at = now() - interval '31 days'")
        .execute(&w.pool)
        .await
        .unwrap();
    let month = Duration::from_secs(30 * 86_400);
    assert_eq!(warm::drop_stale_scopes(&w.pool, month).await.unwrap(), 1);
    let left: Vec<Uuid> = sqlx::query_scalar("SELECT conversation_id FROM warm_sandbox_scope")
        .fetch_all(&w.pool)
        .await
        .unwrap();
    assert_eq!(left, vec![a]);
    // after the drop the generation restarts at 1
    assert_eq!(start(&w, b).await.generation, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_starts_of_one_scope_create_exactly_one_row() {
    let (pool, _g) = kubeclaw_test_support::fresh_db_with(
        sqlx::postgres::PgPoolOptions::new().max_connections(16),
    )
    .await;
    insert_channel(&pool, "c1", "none").await;
    let user = insert_user(&pool, "alice", None, "active").await;
    let conv = Uuid::new_v4();
    ensure_conv(&pool, conv).await;
    let mut tasks = Vec::new();
    for _ in 0..10 {
        let pool = pool.clone();
        tasks.push(tokio::spawn(async move {
            let id = Uuid::new_v4();
            let pod = format!("warm-{id}");
            warm::start_row(
                &pool,
                &NewWarm {
                    id,
                    sandbox: "box",
                    principal: user,
                    conversation_id: conv,
                    task_id: None,
                    pod_name: &pod,
                    fingerprint: "f",
                    lifetime: LIFE,
                },
                CAPS,
                Uuid::new_v4(),
                LEASE,
            )
            .await
        }));
    }
    let (mut ok, mut exists) = (0, 0);
    for t in tasks {
        match t.await.unwrap() {
            Ok(_) => ok += 1,
            Err(StartError::Exists) => exists += 1,
            Err(e) => panic!("{e}"),
        }
    }
    assert_eq!((ok, exists), (1, 9));
    let g: i32 = sqlx::query_scalar("SELECT generation FROM warm_sandbox_scope")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(g, 1, "failed starts roll the scope bump back");
}

#[tokio::test]
async fn start_refuses_an_erased_conversation_or_a_disabled_principal() {
    let w = world().await;
    let conv: Uuid = sqlx::query_scalar("INSERT INTO conversation (id, channel_instance_id, conversation_ref) VALUES (gen_random_uuid(), 'c1', 'room') RETURNING id")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    start(&w, conv).await;
    kubeclaw_store::conversation::erase(&w.pool, "c1", "room")
        .await
        .unwrap()
        .unwrap();
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM conversation WHERE id = $1")
        .bind(conv)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(n, 0, "erase deleted the conversation");
    let id = Uuid::new_v4();
    let r = warm::start_row(
        &w.pool,
        &NewWarm {
            id,
            sandbox: "box",
            principal: w.user,
            conversation_id: conv,
            task_id: None,
            pod_name: "p",
            fingerprint: "f",
            lifetime: LIFE,
        },
        CAPS,
        w.me,
        LEASE,
    )
    .await;
    assert!(matches!(r, Err(StartError::Gone)), "{r:?}");
    assert!(warm::get(&w.pool, id).await.unwrap().is_none());

    let other = insert_user(&w.pool, "bob", None, "active").await;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(other)
        .execute(&w.pool)
        .await
        .unwrap();
    let r = start_with(&w, "box", other, Uuid::new_v4(), CAPS).await;
    assert!(matches!(r, Err(StartError::Gone)), "{r:?}");
    let r = start_with(&w, "box", Uuid::new_v4(), Uuid::new_v4(), CAPS).await;
    assert!(
        matches!(r, Err(StartError::Gone)),
        "an unknown principal: {r:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_start_racing_a_conversation_erase_leaves_no_live_row() {
    let w = world().await;
    for i in 0..10 {
        let conv: Uuid = sqlx::query_scalar("INSERT INTO conversation (id, channel_instance_id, conversation_ref) VALUES (gen_random_uuid(), 'c1', $1) RETURNING id")
            .bind(format!("room{i}"))
            .fetch_one(&w.pool)
            .await
            .unwrap();
        let (pool, user, me) = (w.pool.clone(), w.user, w.me);
        let starter = tokio::spawn(async move {
            let id = Uuid::new_v4();
            warm::start_row(
                &pool,
                &NewWarm {
                    id,
                    sandbox: "box",
                    principal: user,
                    conversation_id: conv,
                    task_id: None,
                    pod_name: "p",
                    fingerprint: "f",
                    lifetime: LIFE,
                },
                CAPS,
                me,
                LEASE,
            )
            .await
        });
        kubeclaw_store::conversation::erase(&w.pool, "c1", &format!("room{i}"))
            .await
            .unwrap()
            .unwrap();
        let _ = starter.await.unwrap();
        let live: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM warm_sandbox WHERE conversation_id = $1 AND state <> 'stopping'",
        )
        .bind(conv)
        .fetch_one(&w.pool)
        .await
        .unwrap();
        assert_eq!(live, 0, "round {i}");
    }
}

#[tokio::test]
async fn stop_orphaned_stops_live_rows_of_vanished_conversations() {
    let w = world().await;
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    let orphan = start(&w, a).await;
    let kept = start(&w, b).await;
    assert!(warm::stop_orphaned(&w.pool).await.unwrap().is_empty());
    sqlx::query("DELETE FROM conversation WHERE id = $1")
        .bind(a)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        warm::stop_orphaned(&w.pool).await.unwrap(),
        vec![stopped(orphan.id, "erased")]
    );
    assert_eq!(
        warm::get(&w.pool, kept.id).await.unwrap().unwrap().state,
        "starting"
    );
    assert!(
        warm::stop_orphaned(&w.pool).await.unwrap().is_empty(),
        "stopping rows are not reported again"
    );
}

#[tokio::test]
async fn a_non_numeric_idle_seconds_does_not_abort_the_sweep() {
    let w = world().await;
    sqlx::query(
        "INSERT INTO sandbox_manifest (name, image, description, commands, network, limits, approval, warm) \
         VALUES ('box', 'i@sha256:' || repeat('a', 64), 'd', '{\"mode\":\"any\"}', 'none', '{}', 'always', '{\"idle_seconds\": \"x\"}')",
    )
    .execute(&w.pool)
    .await
    .unwrap();
    let r = ready(&w, Uuid::new_v4()).await;
    sqlx::query("UPDATE warm_sandbox SET last_used_at = now() - interval '901 seconds'")
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        warm::stop_idle_and_expired(&w.pool, LIFE).await.unwrap(),
        vec![stopped(r.id, "idle")],
        "falls back to the 900 s default"
    );
}

#[tokio::test]
async fn mark_busy_is_conditional_on_owner_and_starting() {
    let w = world().await;
    let r = start(&w, Uuid::new_v4()).await;
    assert!(
        !warm::mark_busy(&w.pool, r.id, Uuid::new_v4(), LEASE)
            .await
            .unwrap(),
        "wrong owner"
    );
    assert!(warm::mark_busy(&w.pool, r.id, w.me, LEASE).await.unwrap());
    assert!(
        !warm::mark_busy(&w.pool, r.id, w.me, LEASE).await.unwrap(),
        "busy is not starting"
    );
    assert!(warm::release(&w.pool, r.id, w.me, None).await.unwrap());
    assert!(
        !warm::mark_busy(&w.pool, r.id, w.me, LEASE).await.unwrap(),
        "ready is not starting"
    );
    let s = start(&w, Uuid::new_v4()).await;
    assert!(warm::mark_stopping(&w.pool, s.id, "failed").await.unwrap());
    assert!(
        !warm::mark_busy(&w.pool, s.id, w.me, LEASE).await.unwrap(),
        "stopping"
    );
}

/// docs/specs/2026-12-30-v2-run-file-export.md 8.3 step 4: a busy row records `moving_until`; release clears it.
#[tokio::test]
async fn begin_move_sets_moving_until_and_release_clears_it() {
    let w = world().await;
    let conv = Uuid::new_v4();
    let r = ready(&w, conv).await;
    let moving = |id: Uuid| {
        let pool = w.pool.clone();
        async move { warm::get(&pool, id).await.unwrap().unwrap().moving_until }
    };
    assert_eq!(moving(r.id).await, None, "a fresh row is not moving");
    assert!(!warm::begin_move(&w.pool, r.id, w.me, Duration::from_secs(630)).await.unwrap(), "a ready row is not busy");
    assert!(matches!(claim(&w, conv).await, Claim::Claimed(_)));
    assert!(!warm::begin_move(&w.pool, r.id, Uuid::new_v4(), Duration::from_secs(630)).await.unwrap(), "another owner cannot start a move");
    assert!(warm::begin_move(&w.pool, r.id, w.me, Duration::from_secs(630)).await.unwrap());
    let until = moving(r.id).await.expect("set");
    let secs = (until - chrono::Utc::now()).num_seconds();
    assert!((620..=630).contains(&secs), "{secs}");
    assert!(warm::release(&w.pool, r.id, w.me, None).await.unwrap());
    assert_eq!(moving(r.id).await, None);
    assert!(!warm::begin_move(&w.pool, r.id, w.me, Duration::from_secs(630)).await.unwrap(), "released: not busy");
}

//! Task-scoped warm sandbox rows: `kubeclaw_store::warm_sandbox` keys by an optional task
//! (docs/specs/2026-12-23-v2-task-workspaces.md TW4, TW5, TW14).

use kubeclaw_store::warm_sandbox::{
    self as warm, CapKind, Caps, Claim, NewWarm, StartError, WarmRow,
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

struct World {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    user: Uuid,
    conv: Uuid,
    me: Uuid,
}

async fn world() -> World {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "c1", "none").await;
    let user = insert_user(&pool, "alice", None, "active").await;
    let conv = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO conversation (id, channel_instance_id, conversation_ref) VALUES ($1, 'c1', $1::text)",
    )
    .bind(conv)
    .execute(&pool)
    .await
    .unwrap();
    World {
        pool,
        _g: g,
        user,
        conv,
        me: Uuid::new_v4(),
    }
}

/// A running task of the world's user and conversation.
async fn running_task(w: &World) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, \
            conversation_ref, conversation_id, origin_turn_id, description, status, deadline_at) \
         VALUES ($1, 'agent', 'general', $2, $2, $3, 'c1', 'ref', $4, 't1', 'subagent', 'running', now() + interval '1 hour')",
    )
    .bind(id)
    .bind(format!("agent:{id}"))
    .bind(w.user)
    .bind(w.conv)
    .execute(&w.pool)
    .await
    .unwrap();
    id
}

async fn end_task(w: &World, id: Uuid, status: &str) {
    let sql = match status {
        "completed" => {
            "UPDATE task SET status = 'completed', ended_at = now(), result_preview = 'ok', result_is_error = false, delivery_status = 'pending' WHERE id = $1"
        }
        "cancelled" => {
            "UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'test' WHERE id = $1"
        }
        other => panic!("unsupported status {other}"),
    };
    sqlx::query(sql).bind(id).execute(&w.pool).await.unwrap();
}

async fn start_in(
    w: &World,
    sandbox: &str,
    task: Option<Uuid>,
    caps: Caps,
) -> Result<WarmRow, StartError> {
    let id = Uuid::new_v4();
    let pod = format!("warm-{id}");
    warm::start_row(
        &w.pool,
        &NewWarm {
            id,
            sandbox,
            principal: w.user,
            conversation_id: w.conv,
            task_id: task,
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

async fn make_ready(w: &World, r: &WarmRow) {
    assert!(warm::mark_busy(&w.pool, r.id, w.me, LEASE).await.unwrap());
    assert!(warm::release(&w.pool, r.id, w.me, None).await.unwrap());
}

async fn count(w: &World, table: &str) -> i64 {
    sqlx::query_scalar(&format!("SELECT count(*) FROM {table}"))
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_conversation_row_and_a_task_row_of_one_sandbox_coexist_and_never_claim_each_other() {
    let w = world().await;
    let (t1, t2) = (running_task(&w).await, running_task(&w).await);
    let conv_row = start_in(&w, "box", None, CAPS).await.unwrap();
    let r1 = start_in(&w, "box", Some(t1), CAPS).await.unwrap();
    let r2 = start_in(&w, "box", Some(t2), CAPS).await.unwrap();
    assert_eq!(conv_row.task_id, None);
    assert_eq!(r1.task_id, Some(t1));
    assert_eq!(
        (conv_row.generation, r1.generation, r2.generation),
        (1, 1, 1)
    );
    for r in [&conv_row, &r1, &r2] {
        make_ready(&w, r).await;
    }
    for (task, want) in [(None, conv_row.id), (Some(t1), r1.id), (Some(t2), r2.id)] {
        let Claim::Claimed(c) =
            warm::claim(&w.pool, "box", w.user, w.conv, task, "fp1", w.me, LEASE)
                .await
                .unwrap()
        else {
            panic!("not claimed for {task:?}");
        };
        assert_eq!(c.id, want);
        assert_eq!(c.task_id, task);
        let peeked = warm::peek(&w.pool, "box", w.user, w.conv, task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(peeked.id, want);
    }
    let other = Uuid::new_v4();
    assert!(warm::peek(&w.pool, "box", w.user, w.conv, Some(other))
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        warm::claim(
            &w.pool,
            "box",
            w.user,
            w.conv,
            Some(other),
            "fp1",
            w.me,
            LEASE
        )
        .await
        .unwrap(),
        Claim::None
    );
}

#[tokio::test]
async fn start_row_refuses_a_task_that_is_not_running() {
    let w = world().await;
    let done = running_task(&w).await;
    end_task(&w, done, "completed").await;
    let cancelled = running_task(&w).await;
    end_task(&w, cancelled, "cancelled").await;
    for task in [Uuid::new_v4(), done, cancelled] {
        let r = start_in(&w, "box", Some(task), CAPS).await;
        assert!(matches!(r, Err(StartError::TaskEnded)), "{task}: {r:?}");
    }
    assert_eq!(count(&w, "warm_sandbox").await, 0);
    assert_eq!(count(&w, "warm_sandbox_scope").await, 0);

    // A missing conversation stays the distinct `Gone`.
    let id = Uuid::new_v4();
    let r = warm::start_row(
        &w.pool,
        &NewWarm {
            id,
            sandbox: "box",
            principal: w.user,
            conversation_id: Uuid::new_v4(),
            task_id: None,
            pod_name: "p",
            fingerprint: "fp1",
            lifetime: LIFE,
        },
        CAPS,
        w.me,
        LEASE,
    )
    .await;
    assert!(matches!(r, Err(StartError::Gone)), "{r:?}");
    assert_eq!(StartError::TaskEnded.to_string(), "the task has ended");
}

#[tokio::test]
async fn the_per_principal_cap_counts_task_rows_and_conversation_rows_separately() {
    let w = world().await;
    let caps = Caps {
        per_principal: 1,
        task_per_principal: 2,
        total: 10,
    };
    let tasks = [
        running_task(&w).await,
        running_task(&w).await,
        running_task(&w).await,
    ];
    start_in(&w, "box", None, caps).await.unwrap();
    let first = start_in(&w, "box", Some(tasks[0]), caps).await.unwrap();
    start_in(&w, "box", Some(tasks[1]), caps).await.unwrap();
    let third = start_in(&w, "box", Some(tasks[2]), caps).await;
    assert!(
        matches!(third, Err(StartError::CapExceeded(CapKind::PerPrincipal))),
        "{third:?}"
    );
    // A stopping task row still counts.
    assert!(warm::mark_stopping(&w.pool, first.id, "idle")
        .await
        .unwrap());
    let third = start_in(&w, "box", Some(tasks[2]), caps).await;
    assert!(
        matches!(third, Err(StartError::CapExceeded(CapKind::PerPrincipal))),
        "{third:?}"
    );
    // The conversation cap is its own.
    let second_conv = start_in(&w, "other", None, caps).await;
    assert!(
        matches!(
            second_conv,
            Err(StartError::CapExceeded(CapKind::PerPrincipal))
        ),
        "{second_conv:?}"
    );

    // `total` counts both kinds.
    let w = world().await;
    let caps = Caps {
        per_principal: 10,
        task_per_principal: 10,
        total: 3,
    };
    let (a, b, c) = (
        running_task(&w).await,
        running_task(&w).await,
        running_task(&w).await,
    );
    start_in(&w, "box", None, caps).await.unwrap();
    start_in(&w, "box", Some(a), caps).await.unwrap();
    start_in(&w, "box", Some(b), caps).await.unwrap();
    for task in [Some(c), None] {
        let sandbox = if task.is_some() { "box" } else { "other" };
        let r = start_in(&w, sandbox, task, caps).await;
        assert!(
            matches!(r, Err(StartError::CapExceeded(CapKind::Total))),
            "{task:?}: {r:?}"
        );
    }
}

#[tokio::test]
async fn the_ceiling_clause_applies_only_to_conversation_rows() {
    let w = world().await;
    let t = running_task(&w).await;
    let conv_row = start_in(&w, "box", None, CAPS).await.unwrap();
    let task_row = start_in(&w, "box", Some(t), CAPS).await.unwrap();
    for r in [&conv_row, &task_row] {
        make_ready(&w, r).await;
    }
    sqlx::query(
        "UPDATE warm_sandbox SET created_at = now() - interval '5 hours', expires_at = now() + interval '19 hours'",
    )
    .execute(&w.pool)
    .await
    .unwrap();
    let stopped = warm::stop_idle_and_expired(&w.pool, Duration::from_secs(4 * 3600))
        .await
        .unwrap();
    assert_eq!(stopped.len(), 1, "{stopped:?}");
    assert_eq!(stopped[0].id, conv_row.id);
    assert_eq!(stopped[0].reason, "expired");
    let task_state = warm::get(&w.pool, task_row.id)
        .await
        .unwrap()
        .unwrap()
        .state;
    assert_eq!(task_state, "ready");

    // The `expires_at` clause still applies to a task row.
    sqlx::query("UPDATE warm_sandbox SET expires_at = now() - interval '1 second' WHERE id = $1")
        .bind(task_row.id)
        .execute(&w.pool)
        .await
        .unwrap();
    let stopped = warm::stop_idle_and_expired(&w.pool, Duration::from_secs(4 * 3600))
        .await
        .unwrap();
    assert_eq!(stopped.len(), 1, "{stopped:?}");
    assert_eq!(stopped[0].id, task_row.id);
    assert_eq!(stopped[0].reason, "expired");
}

#[tokio::test]
async fn drop_stale_scopes_keeps_a_task_scope_that_has_a_row_and_ignores_other_tasks() {
    let w = world().await;
    let (live, gone) = (running_task(&w).await, Uuid::new_v4());
    start_in(&w, "box", Some(live), CAPS).await.unwrap();
    for (sandbox, task) in [("lonely", None), ("box", Some(gone))] {
        sqlx::query(
            "INSERT INTO warm_sandbox_scope (sandbox, principal, conversation_id, task_id, generation) VALUES ($1, $2, $3, $4, 1)",
        )
        .bind(sandbox)
        .bind(w.user)
        .bind(w.conv)
        .bind(task)
        .execute(&w.pool)
        .await
        .unwrap();
    }
    // A conversation row of the same sandbox must not keep the task scope of another task alive either.
    start_in(&w, "box", None, CAPS).await.unwrap();
    sqlx::query("UPDATE warm_sandbox_scope SET touched_at = now() - interval '31 days'")
        .execute(&w.pool)
        .await
        .unwrap();
    let dropped = warm::drop_stale_scopes(&w.pool, Duration::from_secs(30 * 86400))
        .await
        .unwrap();
    assert_eq!(dropped, 2);
    let left: Vec<(String, Option<Uuid>)> = sqlx::query_as(
        "SELECT sandbox, task_id FROM warm_sandbox_scope ORDER BY task_id NULLS FIRST",
    )
    .fetch_all(&w.pool)
    .await
    .unwrap();
    assert_eq!(
        left,
        vec![("box".to_string(), None), ("box".to_string(), Some(live))]
    );
}

#[derive(Debug)]
struct Stub(&'static str);

impl std::fmt::Display for Stub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "stub {}", self.0)
    }
}

impl std::error::Error for Stub {}

impl sqlx::error::DatabaseError for Stub {
    fn message(&self) -> &str {
        "stub"
    }
    fn code(&self) -> Option<std::borrow::Cow<'_, str>> {
        Some(self.0.into())
    }
    fn as_error(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
        self
    }
    fn as_error_mut(&mut self) -> &mut (dyn std::error::Error + Send + Sync + 'static) {
        self
    }
    fn into_error(self: Box<Self>) -> Box<dyn std::error::Error + Send + Sync + 'static> {
        self
    }
    fn kind(&self) -> sqlx::error::ErrorKind {
        sqlx::error::ErrorKind::Other
    }
}

#[test]
fn a_deadlock_or_serialization_failure_is_the_retryable_busy_variant() {
    for code in ["40P01", "40001"] {
        let e = StartError::from(sqlx::Error::Database(Box::new(Stub(code))));
        assert!(matches!(e, StartError::Busy), "{code}: {e:?}");
    }
    let other = StartError::from(sqlx::Error::Database(Box::new(Stub("23503"))));
    assert!(matches!(other, StartError::Db(_)), "{other:?}");
    assert_eq!(StartError::Busy.to_string(), "the database was busy");
}

// ---------- managed volumes: the task scope, key and retention ----------

use kubeclaw_store::volume::{
    self as vol, CapKind as VolCapKind, Caps as VolCaps, ClassPutError, ClassPutOutcome,
    CreateError, VolumeClass,
};

const VOL_CAPS: VolCaps = VolCaps {
    per_principal: 10,
    principal_mib: 100_000,
    total: 100,
};

fn class(name: &str, scope: &str) -> VolumeClass {
    let task = scope == "task";
    VolumeClass {
        name: name.to_string(),
        scope: scope.to_string(),
        size_mib: Some(64),
        storage_class: None,
        idle_days: if task { None } else { Some(7) },
        claim: None,
        description: String::new(),
        retain_seconds: 0,
    }
}

async fn put(w: &World, c: &VolumeClass) {
    vol::put_class(&w.pool, c).await.unwrap();
}

async fn make_vol(
    w: &World,
    class: &str,
    conv: Option<Uuid>,
    task: Option<Uuid>,
    caps: VolCaps,
) -> Result<vol::VolumeRow, CreateError> {
    vol::create_instance(
        &w.pool,
        Uuid::new_v4(),
        class,
        w.user,
        conv,
        task,
        caps,
        w.me,
        LEASE,
    )
    .await
}

#[tokio::test]
async fn put_class_round_trips_retain_seconds_and_keeps_scope_immutable() {
    let w = world().await;
    let mut c = class("scratch", "task");
    c.retain_seconds = 3600;
    assert_eq!(
        vol::put_class(&w.pool, &c).await.unwrap(),
        ClassPutOutcome::Created
    );
    assert_eq!(
        vol::get_class(&w.pool, "scratch")
            .await
            .unwrap()
            .unwrap()
            .retain_seconds,
        3600
    );
    assert_eq!(
        vol::task_class_names(&w.pool).await.unwrap(),
        vec!["scratch".to_string()]
    );

    let t = running_task(&w).await;
    make_vol(&w, "scratch", Some(w.conv), Some(t), VOL_CAPS)
        .await
        .unwrap();

    let mut changed = c.clone();
    changed.scope = "conversation".into();
    changed.idle_days = Some(3);
    changed.retain_seconds = 0;
    match vol::put_class(&w.pool, &changed).await {
        Err(ClassPutError::Immutable { field, .. }) => assert_eq!(field, "scope"),
        other => panic!("expected Immutable scope, got {other:?}"),
    }
    let mut retained = c.clone();
    retained.retain_seconds = 60;
    assert_eq!(
        vol::put_class(&w.pool, &retained).await.unwrap(),
        ClassPutOutcome::Updated
    );
    assert_eq!(
        vol::get_class(&w.pool, "scratch")
            .await
            .unwrap()
            .unwrap()
            .retain_seconds,
        60
    );
}

#[tokio::test]
async fn create_instance_for_a_task_scope_needs_a_running_task_and_a_conversation() {
    let w = world().await;
    put(&w, &class("scratch", "task")).await;
    put(&w, &class("convvol", "conversation")).await;
    put(&w, &class("princ", "principal")).await;
    let t = running_task(&w).await;

    let row = make_vol(&w, "scratch", Some(w.conv), Some(t), VOL_CAPS)
        .await
        .unwrap();
    assert_eq!(row.scope, "task");
    assert_eq!(row.task_id, Some(t));
    assert_eq!(row.conversation_id, Some(w.conv));
    assert_eq!(row.size_mib, 64);
    assert_eq!(row.holder_warm_id, None);

    let done = running_task(&w).await;
    end_task(&w, done, "completed").await;
    assert!(matches!(
        make_vol(&w, "scratch", Some(w.conv), Some(done), VOL_CAPS).await,
        Err(CreateError::TaskEnded)
    ));
    assert!(matches!(
        make_vol(&w, "scratch", Some(w.conv), Some(Uuid::new_v4()), VOL_CAPS).await,
        Err(CreateError::TaskEnded)
    ));
    assert_eq!(CreateError::TaskEnded.to_string(), "the task has ended");

    assert!(matches!(
        make_vol(&w, "scratch", None, Some(t), VOL_CAPS).await,
        Err(CreateError::BadScope)
    ));
    assert!(matches!(
        make_vol(&w, "scratch", Some(w.conv), None, VOL_CAPS).await,
        Err(CreateError::BadScope)
    ));
    assert!(matches!(
        make_vol(&w, "convvol", Some(w.conv), Some(t), VOL_CAPS).await,
        Err(CreateError::BadScope)
    ));
    assert!(matches!(
        make_vol(&w, "princ", None, Some(t), VOL_CAPS).await,
        Err(CreateError::BadScope)
    ));
}

#[tokio::test]
async fn volumes_of_three_scopes_coexist_and_are_found_by_their_own_key() {
    let w = world().await;
    put(&w, &class("p", "principal")).await;
    put(&w, &class("c", "conversation")).await;
    put(&w, &class("t", "task")).await;
    let (t1, t2) = (running_task(&w).await, running_task(&w).await);

    let rp = make_vol(&w, "p", None, None, VOL_CAPS).await.unwrap();
    let rc = make_vol(&w, "c", Some(w.conv), None, VOL_CAPS)
        .await
        .unwrap();
    let r1 = make_vol(&w, "t", Some(w.conv), Some(t1), VOL_CAPS)
        .await
        .unwrap();
    let r2 = make_vol(&w, "t", Some(w.conv), Some(t2), VOL_CAPS)
        .await
        .unwrap();
    assert!(matches!(
        make_vol(&w, "t", Some(w.conv), Some(t1), VOL_CAPS).await,
        Err(CreateError::Exists)
    ));

    let get = |class: &'static str, conv, task| {
        let pool = w.pool.clone();
        let user = w.user;
        async move {
            vol::get_instance_for(&pool, class, user, conv, task)
                .await
                .unwrap()
                .map(|r| r.id)
        }
    };
    assert_eq!(get("p", None, None).await, Some(rp.id));
    assert_eq!(get("c", Some(w.conv), None).await, Some(rc.id));
    assert_eq!(get("t", Some(w.conv), Some(t1)).await, Some(r1.id));
    assert_eq!(get("t", Some(w.conv), Some(t2)).await, Some(r2.id));
    assert_eq!(get("t", Some(w.conv), None).await, None);
    assert_eq!(get("t", None, None).await, None);
}

#[tokio::test]
async fn task_volumes_count_toward_the_per_user_caps() {
    let w = world().await;
    put(&w, &class("c1", "conversation")).await;
    put(&w, &class("c2", "conversation")).await;
    put(&w, &class("t", "task")).await;
    put(&w, &class("t2", "task")).await;
    let t = running_task(&w).await;
    let caps = VolCaps {
        per_principal: 3,
        ..VOL_CAPS
    };

    make_vol(&w, "c1", Some(w.conv), None, caps).await.unwrap();
    make_vol(&w, "c2", Some(w.conv), None, caps).await.unwrap();
    make_vol(&w, "t", Some(w.conv), Some(t), caps)
        .await
        .unwrap();
    assert!(matches!(
        make_vol(&w, "t2", Some(w.conv), Some(t), caps).await,
        Err(CreateError::CapExceeded(VolCapKind::PerPrincipal))
    ));

    // The size cap counts the task volume's size: 64 MiB held, another 64 passes the 100 MiB cap.
    let w2 = world().await;
    put(&w2, &class("a", "conversation")).await;
    put(&w2, &class("t", "task")).await;
    let t2 = running_task(&w2).await;
    let mib = VolCaps {
        principal_mib: 100,
        ..VOL_CAPS
    };
    make_vol(&w2, "t", Some(w2.conv), Some(t2), mib)
        .await
        .unwrap();
    assert!(matches!(
        make_vol(&w2, "a", Some(w2.conv), None, mib).await,
        Err(CreateError::CapExceeded(VolCapKind::PrincipalMib))
    ));
}

// ---------- holds: a warm pod holds its task volumes through a row ----------

use kubeclaw_store::volume::Acquire;
use kubeclaw_store::warm_sandbox::Holds;

/// A `busy`, provisioned task volume of class `class`, owned by `w.me` with a live lease.
async fn leased_task_volume(w: &World, class: &str, task: Uuid) -> vol::VolumeRow {
    let row = make_vol(w, class, Some(w.conv), Some(task), VOL_CAPS)
        .await
        .unwrap();
    assert!(vol::mark_provisioned(&w.pool, row.id, w.me).await.unwrap());
    vol::get_instance(&w.pool, row.id).await.unwrap().unwrap()
}

async fn start_holding(
    w: &World,
    task: Uuid,
    volumes: &[Uuid],
    owner: Uuid,
) -> Result<WarmRow, StartError> {
    let id = Uuid::new_v4();
    let pod = format!("warm-{id}");
    warm::start_row_with_holds(
        &w.pool,
        &NewWarm {
            id,
            sandbox: "box",
            principal: w.user,
            conversation_id: w.conv,
            task_id: Some(task),
            pod_name: &pod,
            fingerprint: "fp1",
            lifetime: LIFE,
        },
        CAPS,
        w.me,
        LEASE,
        &Holds { volumes, owner },
    )
    .await
}

async fn volume(w: &World, id: Uuid) -> vol::VolumeRow {
    vol::get_instance(&w.pool, id).await.unwrap().unwrap()
}

#[tokio::test]
async fn a_per_call_lease_converts_into_a_hold_at_start() {
    let w = world().await;
    put(&w, &class("scratch", "task")).await;
    let t = running_task(&w).await;
    let v = leased_task_volume(&w, "scratch", t).await;
    assert_eq!(v.owner_instance, Some(w.me));
    assert!(v.lease_until.is_some());

    let warm_row = start_holding(&w, t, &[v.id], w.me).await.unwrap();
    let held = volume(&w, v.id).await;
    assert_eq!(held.holder_warm_id, Some(warm_row.id));
    assert_eq!(held.owner_instance, None);
    assert_eq!(held.lease_until, None);
    assert_eq!(held.state, "busy");
    let listed = vol::held_by(&w.pool, warm_row.id).await.unwrap();
    assert_eq!(listed.iter().map(|r| r.id).collect::<Vec<_>>(), vec![v.id]);
}

#[tokio::test]
async fn a_conversion_that_matches_nothing_rolls_everything_back() {
    let w = world().await;
    put(&w, &class("scratch", "task")).await;
    let t = running_task(&w).await;

    async fn assert_untouched(w: &World, v: Uuid) {
        assert_eq!(count(w, "warm_sandbox").await, 0);
        assert_eq!(count(w, "warm_sandbox_scope").await, 0);
        let row = volume(w, v).await;
        assert_eq!(row.holder_warm_id, None);
    }

    // Lease expired.
    let v = leased_task_volume(&w, "scratch", t).await;
    sqlx::query(
        "UPDATE managed_volume SET lease_until = now() - interval '1 minute' WHERE id = $1",
    )
    .bind(v.id)
    .execute(&w.pool)
    .await
    .unwrap();
    assert!(matches!(
        start_holding(&w, t, &[v.id], w.me).await,
        Err(StartError::VolumeBusy(id)) if id == v.id
    ));
    assert_untouched(&w, v.id).await;
    assert_eq!(volume(&w, v.id).await.owner_instance, Some(w.me));

    // Owner mismatch.
    sqlx::query(
        "UPDATE managed_volume SET lease_until = now() + interval '1 minute' WHERE id = $1",
    )
    .bind(v.id)
    .execute(&w.pool)
    .await
    .unwrap();
    assert!(matches!(
        start_holding(&w, t, &[v.id], Uuid::new_v4()).await,
        Err(StartError::VolumeBusy(id)) if id == v.id
    ));
    assert_untouched(&w, v.id).await;

    // Already held by another row. (This case fails on the owner match: the shape CHECK forces owner NULL under a holder, so
    // `holder_warm_id IS NULL` in the conversion is defensive.)
    sqlx::query(
        "UPDATE managed_volume SET holder_warm_id = $2, owner_instance = NULL, lease_until = NULL WHERE id = $1",
    )
    .bind(v.id)
    .bind(Uuid::new_v4())
    .execute(&w.pool)
    .await
    .unwrap();
    assert!(matches!(
        start_holding(&w, t, &[v.id], w.me).await,
        Err(StartError::VolumeBusy(id)) if id == v.id
    ));
    assert_eq!(count(&w, "warm_sandbox").await, 0);

    // Unprovisioned.
    put(&w, &class("fresh", "task")).await;
    let u = make_vol(&w, "fresh", Some(w.conv), Some(t), VOL_CAPS)
        .await
        .unwrap();
    assert!(matches!(
        start_holding(&w, t, &[u.id], w.me).await,
        Err(StartError::VolumeBusy(id)) if id == u.id
    ));
    assert_untouched(&w, u.id).await;

    // Two volumes, the one with the GREATER id fails: the holds are taken in ascending id, so the first is converted before the second
    // fails and its rollback is always exercised.
    put(&w, &class("a", "task")).await;
    put(&w, &class("b", "task")).await;
    let a = leased_task_volume(&w, "a", t).await;
    let b = leased_task_volume(&w, "b", t).await;
    let (first_id, failing) = if a.id < b.id {
        (a.id, b.id)
    } else {
        (b.id, a.id)
    };
    assert!(first_id < failing);
    sqlx::query("UPDATE managed_volume SET provisioned_at = NULL WHERE id = $1")
        .bind(failing)
        .execute(&w.pool)
        .await
        .unwrap();
    assert!(matches!(
        start_holding(&w, t, &[a.id, b.id], w.me).await,
        Err(StartError::VolumeBusy(id)) if id == failing
    ));
    assert_eq!(count(&w, "warm_sandbox").await, 0);
    assert_eq!(count(&w, "warm_sandbox_scope").await, 0);
    let first = volume(&w, first_id).await;
    assert_eq!(first.holder_warm_id, None);
    assert_eq!(first.owner_instance, Some(w.me));
    assert!(first.lease_until.is_some());
}

#[tokio::test]
async fn delete_row_releases_the_hold_busy_to_ready_and_erasing_stays_erasing() {
    let w = world().await;
    put(&w, &class("a", "task")).await;
    put(&w, &class("b", "task")).await;
    let t = running_task(&w).await;
    let a = leased_task_volume(&w, "a", t).await;
    let b = leased_task_volume(&w, "b", t).await;
    let mut ids = [a.id, b.id];
    ids.sort();
    let row = start_holding(&w, t, &ids, w.me).await.unwrap();
    sqlx::query(
        "UPDATE managed_volume SET last_used_at = now() - interval '1 hour', state = CASE WHEN id = $1 THEN 'erasing' ELSE state END \
         WHERE id = ANY($2)",
    )
    .bind(b.id)
    .bind(&ids[..])
    .execute(&w.pool)
    .await
    .unwrap();
    let before = volume(&w, a.id).await.last_used_at;

    // A row that is not stopping is not deleted and releases nothing.
    assert!(!warm::delete_row(&w.pool, row.id).await.unwrap());
    assert_eq!(vol::held_by(&w.pool, row.id).await.unwrap().len(), 2);

    assert!(warm::mark_stopping(&w.pool, row.id, "idle").await.unwrap());
    assert!(warm::delete_row(&w.pool, row.id).await.unwrap());
    assert!(warm::get(&w.pool, row.id).await.unwrap().is_none());
    assert!(vol::held_by(&w.pool, row.id).await.unwrap().is_empty());

    let a_after = volume(&w, a.id).await;
    assert_eq!(a_after.state, "ready");
    assert_eq!(a_after.holder_warm_id, None);
    assert_eq!(a_after.owner_instance, None);
    assert_eq!(a_after.lease_until, None);
    assert!(a_after.last_used_at > before);
    let b_after = volume(&w, b.id).await;
    assert_eq!(b_after.state, "erasing");
    assert_eq!(b_after.holder_warm_id, None);
}

#[tokio::test]
async fn a_hold_blocks_per_call_acquire_the_lapse_sweep_and_the_idle_step() {
    let w = world().await;
    put(&w, &class("scratch", "task")).await;
    let t = running_task(&w).await;
    let v = leased_task_volume(&w, "scratch", t).await;
    let row = start_holding(&w, t, &[v.id], w.me).await.unwrap();

    assert_eq!(
        vol::acquire(&w.pool, v.id, Uuid::new_v4(), LEASE)
            .await
            .unwrap(),
        Acquire::Busy
    );
    // A held row has a NULL owner and lease, which is why the lapse sweep and `release` skip it.
    assert!(vol::lapsed_busy(&w.pool).await.unwrap().is_empty());
    assert!(!vol::release(&w.pool, v.id, w.me).await.unwrap());
    assert!(!vol::release(&w.pool, v.id, row.id).await.unwrap());
    assert_eq!(volume(&w, v.id).await.holder_warm_id, Some(row.id));
}

// ---------- erase paths stop the holder (lock order: warm row before volume row) ----------

/// One task volume of `class`, held by a fresh warm row; returns both.
async fn held_volume(w: &World, class: &str) -> (vol::VolumeRow, WarmRow) {
    // Its own task: a task has one warm row per sandbox and one volume per class.
    let task = running_task(w).await;
    let v = leased_task_volume(w, class, task).await;
    let row = start_holding(w, task, &[v.id], w.me).await.unwrap();
    (v, row)
}

async fn warm_row(w: &World, id: Uuid) -> WarmRow {
    warm::get(&w.pool, id).await.unwrap().unwrap()
}

#[tokio::test]
async fn mark_erasing_stops_the_holder_first() {
    let w = world().await;
    put(&w, &class("scratch", "task")).await;
    let (v, row) = held_volume(&w, "scratch").await;

    assert!(vol::mark_erasing(&w.pool, v.id, "operator").await.unwrap());
    let stopped = warm_row(&w, row.id).await;
    assert_eq!(stopped.state, "stopping");
    assert_eq!(stopped.stop_reason.as_deref(), Some("volume_erased"));
    assert_eq!(stopped.owner_instance, None);
    assert_eq!(stopped.lease_until, None);
    let erased = volume(&w, v.id).await;
    assert_eq!(erased.state, "erasing");
    assert_eq!(erased.stop_reason.as_deref(), Some("operator"));
    assert_eq!(erased.holder_warm_id, Some(row.id));

    // The reap deletes the warm row, which keeps the volume erasing and clears the hold.
    assert!(warm::delete_row(&w.pool, row.id).await.unwrap());
    let after = volume(&w, v.id).await;
    assert_eq!(
        (after.state.as_str(), after.holder_warm_id),
        ("erasing", None)
    );
}

#[tokio::test]
async fn mark_erasing_of_an_unheld_volume_touches_no_warm_row() {
    let w = world().await;
    put(&w, &class("scratch", "task")).await;
    put(&w, &class("other", "task")).await;
    let t = running_task(&w).await;
    let (_, other) = held_volume(&w, "scratch").await;
    let loose = leased_task_volume(&w, "other", t).await;

    assert!(vol::mark_erasing(&w.pool, loose.id, "operator")
        .await
        .unwrap());
    assert!(!vol::mark_erasing(&w.pool, loose.id, "operator")
        .await
        .unwrap());
    assert_eq!(warm_row(&w, other.id).await.state, "starting");
    assert!(!vol::mark_erasing(&w.pool, Uuid::new_v4(), "x")
        .await
        .unwrap());
}

#[tokio::test]
async fn mark_class_erasing_stops_every_holder_of_the_class() {
    let w = world().await;
    put(&w, &class("a", "task")).await;
    put(&w, &class("b", "task")).await;
    let (v1, r1) = held_volume(&w, "a").await;
    let (v2, r2) = held_volume(&w, "a").await;
    let (_, r3) = held_volume(&w, "b").await;

    let moved = vol::mark_class_erasing(&w.pool, "a", "class_deleted")
        .await
        .unwrap();
    let mut ids: Vec<Uuid> = moved.iter().map(|r| r.id).collect();
    ids.sort();
    let mut want = vec![v1.id, v2.id];
    want.sort();
    assert_eq!(ids, want);
    for r in [&r1, &r2] {
        let s = warm_row(&w, r.id).await;
        assert_eq!(s.state, "stopping");
        assert_eq!(s.stop_reason.as_deref(), Some("volume_erased"));
    }
    assert_eq!(warm_row(&w, r3.id).await.state, "starting");
    assert_eq!(volume(&w, v1.id).await.state, "erasing");
}

#[tokio::test]
async fn abandon_shares_the_path_and_never_sees_a_holder() {
    let w = world().await;
    put(&w, &class("scratch", "task")).await;
    let (held, row) = held_volume(&w, "scratch").await;
    // A held row has no owner: abandon by the former owner changes nothing and leaves the pod alone.
    assert!(!vol::abandon(&w.pool, held.id, w.me).await.unwrap());
    assert_eq!(volume(&w, held.id).await.state, "busy");
    assert_eq!(warm_row(&w, row.id).await.state, "starting");

    put(&w, &class("other", "task")).await;
    let t = running_task(&w).await;
    let loose = leased_task_volume(&w, "other", t).await;
    assert!(!vol::abandon(&w.pool, loose.id, Uuid::new_v4())
        .await
        .unwrap());
    assert!(vol::abandon(&w.pool, loose.id, w.me).await.unwrap());
    let gone = volume(&w, loose.id).await;
    assert_eq!(gone.state, "erasing");
    assert_eq!(gone.stop_reason.as_deref(), Some("create_failed"));
    assert_eq!(warm_row(&w, row.id).await.state, "starting");
}

#[tokio::test]
async fn erase_conversation_and_erase_principal_stop_the_holder_of_every_volume_they_mark() {
    let w = world().await;
    put(&w, &class("a", "task")).await;
    put(&w, &class("b", "task")).await;
    let (va, ra) = held_volume(&w, "a").await;
    let (vb, rb) = held_volume(&w, "b").await;
    // One holder is already stopping for another reason: the reason is kept.
    assert!(warm::mark_stopping(&w.pool, rb.id, "idle").await.unwrap());

    let mut tx = w.pool.begin().await.unwrap();
    let pvcs = vol::erase_conversation(&mut tx, w.conv).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(pvcs.len(), 2);
    let a = warm_row(&w, ra.id).await;
    assert_eq!(a.state, "stopping");
    assert_eq!(a.stop_reason.as_deref(), Some("erased"));
    let b = warm_row(&w, rb.id).await;
    assert_eq!(b.stop_reason.as_deref(), Some("idle"));
    assert_eq!(volume(&w, va.id).await.state, "erasing");
    assert_eq!(volume(&w, vb.id).await.holder_warm_id, Some(rb.id));

    // The principal path, after the warm erase in the same transaction.
    let (vc, rc) = held_volume(&w, "a").await;
    let mut tx = w.pool.begin().await.unwrap();
    warm::erase_principal(&mut tx, w.user).await.unwrap();
    let pvcs = vol::erase_principal(&mut tx, w.user).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(pvcs.len(), 3);
    assert_eq!(
        warm_row(&w, rc.id).await.stop_reason.as_deref(),
        Some("erased")
    );
    assert_eq!(volume(&w, vc.id).await.state, "erasing");
}

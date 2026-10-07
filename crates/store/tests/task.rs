use chrono::Utc;
use kubeclaw_store::conversation::{load_or_create_conversation, ConversationId};
use kubeclaw_store::task::{
    self, CancelTaskOutcome, CompleteOutcome, CreateOutcome, DeliveryStatus, InjectOutcome,
    NewTask, TaskBudget, TaskId, TaskStatus, MAX_RUNNING_TASKS_PER_PRINCIPAL,
};
use kubeclaw_store::PrincipalId;
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use serde_json::json;
use sqlx::PgPool;

struct World {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    principal: PrincipalId,
    channel: String,
    conv: ConversationId,
}

async fn world() -> World {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let principal = PrincipalId(insert_user(&pool, "alice", None, "active").await);
    insert_channel(&pool, "chan-1", "none").await;
    let conv = load_or_create_conversation(&pool, "chan-1", "c1")
        .await
        .unwrap();
    World {
        pool,
        _g: g,
        principal,
        channel: "chan-1".into(),
        conv,
    }
}

fn nt<'a>(w: &'a World, capability: &'a str, external_id: &'a str) -> NewTask<'a> {
    NewTask {
        capability,
        external_id,
        principal: w.principal,
        channel_instance: &w.channel,
        conversation_ref: "c1",
        conversation_id: w.conv.0,
        origin_turn_id: "turn-1",
        description: "scan example.org",
        deadline_seconds: 3600,
        refuse: None,
    }
}

async fn created(w: &World, capability: &str, external_id: &str) -> task::TaskRow {
    match task::create_task(&w.pool, &nt(w, capability, external_id))
        .await
        .unwrap()
    {
        CreateOutcome::Created(row) => row,
        other => panic!("expected Created, got {other:?}"),
    }
}

#[tokio::test]
async fn create_binds_the_pinned_context_and_is_idempotent_per_conversation() {
    let w = world().await;
    let row = created(&w, "echo", "Scan-1").await;
    assert_eq!(row.status, TaskStatus::Running);
    assert_eq!(row.delivery, DeliveryStatus::None);
    assert_eq!(
        (
            row.principal,
            row.channel_instance.as_str(),
            row.conversation_ref.as_str()
        ),
        (w.principal, "chan-1", "c1")
    );
    assert_eq!(row.conversation_id, Some(w.conv.0));
    assert_eq!(row.source, "capability");
    assert!(row.deadline_at > Utc::now() + chrono::Duration::minutes(59));

    // The same id (case-folded) from the SAME conversation: Existing, the same row, no second row.
    match task::create_task(&w.pool, &nt(&w, "echo", "scan-1"))
        .await
        .unwrap()
    {
        CreateOutcome::Existing(again) => assert_eq!(again.id, row.id),
        other => panic!("expected Existing, got {other:?}"),
    }
    // From ANOTHER conversation: InUse, nothing created.
    let conv2 = load_or_create_conversation(&w.pool, "chan-1", "c2")
        .await
        .unwrap();
    let mut other = nt(&w, "echo", "SCAN-1");
    other.conversation_ref = "c2";
    other.conversation_id = conv2.0;
    assert!(matches!(
        task::create_task(&w.pool, &other).await.unwrap(),
        CreateOutcome::InUse
    ));
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM task")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(n, 1);
    // Positive control: the same id under another capability is a new task.
    created(&w, "other", "scan-1").await;
    // find_by_external_id folds case too and is capability-scoped.
    assert!(task::find_by_external_id(&w.pool, "echo", "sCaN-1")
        .await
        .unwrap()
        .is_some());
    assert!(task::find_by_external_id(&w.pool, "nobody", "scan-1")
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn create_validates_its_inputs_and_refusals_are_born_cancelled() {
    let w = world().await;
    for bad in ["", ".", "..", "a/b", "a b"] {
        assert!(
            task::create_task(&w.pool, &nt(&w, "echo", bad))
                .await
                .is_err(),
            "{bad:?}"
        );
    }
    let mut over = nt(&w, "echo", "deadline");
    over.deadline_seconds = 604_801;
    assert!(task::create_task(&w.pool, &over).await.is_err());
    over.deadline_seconds = 0;
    assert!(task::create_task(&w.pool, &over).await.is_err());
    over.deadline_seconds = 604_800;
    assert!(
        matches!(
            task::create_task(&w.pool, &over).await.unwrap(),
            CreateOutcome::Created(_)
        ),
        "positive control: exactly 7 days is accepted"
    );

    let mut refused = nt(&w, "echo", "quota-1");
    refused.refuse = Some("quota");
    match task::create_task(&w.pool, &refused).await.unwrap() {
        CreateOutcome::Refused { row, reason } => {
            assert_eq!(reason, "quota");
            assert_eq!(row.status, TaskStatus::Cancelled);
            assert_eq!(row.cancelled_by.as_deref(), Some("system:quota"));
            assert_eq!(row.delivery, DeliveryStatus::None);
        }
        other => panic!("{other:?}"),
    }
    // The id is burned: the same id is now Existing (same conversation), never a second row.
    assert!(matches!(
        task::create_task(&w.pool, &nt(&w, "echo", "quota-1"))
            .await
            .unwrap(),
        CreateOutcome::Existing(_)
    ));
}

#[tokio::test]
async fn a_bad_description_is_a_typed_error_before_any_write() {
    let w = world().await;
    for bad in ["", "a\nb", "a\tb", &"x".repeat(201)] {
        let mut n = nt(&w, "echo", "desc");
        n.description = bad;
        let err = task::create_task(&w.pool, &n).await.expect_err("refused");
        assert_eq!(
            err.downcast_ref::<task::TaskInputError>(),
            Some(&task::TaskInputError::InvalidDescription),
            "{bad:?}"
        );
    }
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM task")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(n, 0, "nothing written");
    let mut ok = nt(&w, "echo", "desc");
    let long = "é".repeat(200);
    ok.description = &long;
    assert!(matches!(
        task::create_task(&w.pool, &ok).await.unwrap(),
        CreateOutcome::Created(_)
    ));
    assert!(task::valid_description("a\u{FFFD}b"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_creates_never_exceed_the_running_cap() {
    let w = world().await;
    let total = MAX_RUNNING_TASKS_PER_PRINCIPAL as usize + 5;
    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(total));
    let mut handles = Vec::new();
    for i in 0..total {
        let pool = w.pool.clone();
        let barrier = barrier.clone();
        let (principal, channel, conv) = (w.principal, w.channel.clone(), w.conv.0);
        handles.push(tokio::spawn(async move {
            let id = format!("c-{i}");
            let new = NewTask {
                capability: "echo",
                external_id: &id,
                principal,
                channel_instance: &channel,
                conversation_ref: "c1",
                conversation_id: conv,
                origin_turn_id: "turn-1",
                description: "d",
                deadline_seconds: 3600,
                refuse: None,
            };
            barrier.wait().await;
            matches!(
                task::create_task(&pool, &new).await.unwrap(),
                CreateOutcome::Created(_)
            )
        }));
    }
    let mut created = 0;
    for h in handles {
        created += usize::from(h.await.unwrap());
    }
    assert_eq!(created, MAX_RUNNING_TASKS_PER_PRINCIPAL as usize);
    let running: i64 = sqlx::query_scalar("SELECT count(*) FROM task WHERE status = 'running'")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(running, MAX_RUNNING_TASKS_PER_PRINCIPAL);
}

#[tokio::test]
async fn the_running_cap_is_per_principal_and_exact() {
    let w = world().await;
    for i in 0..MAX_RUNNING_TASKS_PER_PRINCIPAL {
        created(&w, "echo", &format!("t-{i}")).await; // the 20th is still Created
    }
    match task::create_task(&w.pool, &nt(&w, "echo", "t-21"))
        .await
        .unwrap()
    {
        CreateOutcome::Refused { row, reason } => {
            assert_eq!(reason, "task_limit");
            assert_eq!(row.status, TaskStatus::Cancelled);
        }
        other => panic!("the 21st must be refused: {other:?}"),
    }
    // Another principal is unaffected (positive control for "per principal").
    let bob = PrincipalId(insert_user(&w.pool, "bob", None, "active").await);
    let mut b = nt(&w, "echo", "bobs");
    b.principal = bob;
    assert!(matches!(
        task::create_task(&w.pool, &b).await.unwrap(),
        CreateOutcome::Created(_)
    ));
    // A finished task frees a slot.
    assert!(matches!(
        task::complete_task(
            &w.pool,
            "echo",
            "t-0",
            &json!([{"type":"text","text":"x"}]),
            false
        )
        .await
        .unwrap(),
        CompleteOutcome::Completed(_)
    ));
    assert!(matches!(
        task::create_task(&w.pool, &nt(&w, "echo", "t-22"))
            .await
            .unwrap(),
        CreateOutcome::Created(_)
    ));
}

#[tokio::test]
async fn complete_is_first_result_wins_and_final_after_cancel_or_timeout() {
    let w = world().await;
    created(&w, "echo", "a").await;
    let first = json!([{"type":"text","text":"first result"}]);
    match task::complete_task(&w.pool, "echo", "A", &first, false)
        .await
        .unwrap()
    {
        CompleteOutcome::Completed(row) => {
            assert_eq!(row.status, TaskStatus::Completed);
            assert_eq!(row.delivery, DeliveryStatus::Pending);
            assert_eq!(row.result_preview.as_deref(), Some("first result"));
            assert_eq!(row.result_is_error, Some(false));
            assert!(row.next_attempt_at.is_some() && row.ended_at.is_some());
        }
        other => panic!("{other:?}"),
    }
    // A second completion changes nothing (first result wins).
    match task::complete_task(
        &w.pool,
        "echo",
        "a",
        &json!([{"type":"text","text":"SECOND"}]),
        true,
    )
    .await
    .unwrap()
    {
        CompleteOutcome::AlreadyCompleted(row) => {
            assert_eq!(row.result_preview.as_deref(), Some("first result"));
            assert_eq!(row.status, TaskStatus::Completed);
        }
        other => panic!("{other:?}"),
    }
    // isError => failed.
    created(&w, "echo", "b").await;
    match task::complete_task(&w.pool, "echo", "b", &first, true)
        .await
        .unwrap()
    {
        CompleteOutcome::Completed(row) => assert_eq!(row.status, TaskStatus::Failed),
        other => panic!("{other:?}"),
    }
    // After a cancel: NotRunning, nothing stored (mutation 2 target).
    let c = created(&w, "echo", "c").await;
    assert!(matches!(
        task::cancel_owned_task(&w.pool, w.principal, "chan-1", "c1", TaskId(c.id.0))
            .await
            .unwrap(),
        CancelTaskOutcome::Cancelled
    ));
    assert!(matches!(
        task::complete_task(&w.pool, "echo", "c", &first, false)
            .await
            .unwrap(),
        CompleteOutcome::NotRunning
    ));
    let after = task::get_task(&w.pool, c.id).await.unwrap().unwrap();
    assert_eq!(
        (after.status, after.result_preview, after.delivery),
        (TaskStatus::Cancelled, None, DeliveryStatus::None)
    );
    // Late completion (R12, mutation 24): deadline passed, sweeper not run => timed_out, result discarded.
    let d = created(&w, "echo", "d").await;
    sqlx::query("UPDATE task SET deadline_at = now() - interval '1 second' WHERE id = $1")
        .bind(d.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    assert!(matches!(
        task::complete_task(&w.pool, "echo", "d", &first, false)
            .await
            .unwrap(),
        CompleteOutcome::NotRunning
    ));
    let late = task::get_task(&w.pool, d.id).await.unwrap().unwrap();
    assert_eq!(
        (late.status, late.delivery, late.result_preview),
        (TaskStatus::TimedOut, DeliveryStatus::Pending, None)
    );
    // Unknown id and another capability's id are the same NotFound (positive control: the owner works).
    created(&w, "echo", "e").await;
    assert!(matches!(
        task::complete_task(&w.pool, "other", "e", &first, false)
            .await
            .unwrap(),
        CompleteOutcome::NotFound
    ));
    assert!(matches!(
        task::complete_task(&w.pool, "echo", "never", &first, false)
            .await
            .unwrap(),
        CompleteOutcome::NotFound
    ));
    assert!(matches!(
        task::complete_task(&w.pool, "echo", "e", &first, false)
            .await
            .unwrap(),
        CompleteOutcome::Completed(_)
    ));
}

#[tokio::test]
async fn a_nul_byte_in_a_result_is_scrubbed_not_a_failure() {
    let w = world().await;
    created(&w, "echo", "nul").await;
    let content = json!([{"type":"text","text":"a\u{0}b"}]);
    let row = match task::complete_task(&w.pool, "echo", "nul", &content, false)
        .await
        .unwrap()
    {
        CompleteOutcome::Completed(r) => r,
        other => panic!("{other:?}"),
    };
    assert!(!row.result_preview.unwrap().contains('\u{0}'));
}

#[tokio::test]
async fn cancel_is_scoped_for_the_tool_unscoped_for_the_admin_and_a_noop_on_finished_tasks() {
    let w = world().await;
    let t = created(&w, "echo", "t").await;
    let conv2 = load_or_create_conversation(&w.pool, "chan-1", "c2")
        .await
        .unwrap();
    let _ = conv2;
    // Wrong conversation / wrong principal: NotFound and the row is untouched.
    assert!(matches!(
        task::cancel_owned_task(&w.pool, w.principal, "chan-1", "c2", t.id)
            .await
            .unwrap(),
        CancelTaskOutcome::NotFound
    ));
    let bob = PrincipalId(insert_user(&w.pool, "bob", None, "active").await);
    assert!(matches!(
        task::cancel_owned_task(&w.pool, bob, "chan-1", "c1", t.id)
            .await
            .unwrap(),
        CancelTaskOutcome::NotFound
    ));
    assert_eq!(
        task::get_task(&w.pool, t.id).await.unwrap().unwrap().status,
        TaskStatus::Running
    );
    // The owner cancels.
    assert!(matches!(
        task::cancel_owned_task(&w.pool, w.principal, "chan-1", "c1", t.id)
            .await
            .unwrap(),
        CancelTaskOutcome::Cancelled
    ));
    let row = task::get_task(&w.pool, t.id).await.unwrap().unwrap();
    assert_eq!(row.cancelled_by, Some(format!("tool:{}", w.principal.0)));
    // Cancelling again is a no-op reporting the ACTUAL status.
    match task::cancel_owned_task(&w.pool, w.principal, "chan-1", "c1", t.id)
        .await
        .unwrap()
    {
        CancelTaskOutcome::AlreadyFinished(s) => assert_eq!(s, TaskStatus::Cancelled),
        other => panic!("{other:?}"),
    }
    // A completed task with a PENDING delivery: cancel is a no-op and must NOT touch the delivery (mutation 13).
    let done = created(&w, "echo", "done").await;
    task::complete_task(
        &w.pool,
        "echo",
        "done",
        &json!([{"type":"text","text":"r"}]),
        false,
    )
    .await
    .unwrap();
    match task::cancel_owned_task(&w.pool, w.principal, "chan-1", "c1", done.id)
        .await
        .unwrap()
    {
        CancelTaskOutcome::AlreadyFinished(s) => assert_eq!(s, TaskStatus::Completed),
        other => panic!("{other:?}"),
    }
    let kept = task::get_task(&w.pool, done.id).await.unwrap().unwrap();
    assert_eq!(
        (kept.status, kept.delivery),
        (TaskStatus::Completed, DeliveryStatus::Pending)
    );
    // Admin: unscoped.
    let other = created(&w, "echo", "other").await;
    let admin = PrincipalId(insert_user(&w.pool, "root", None, "active").await);
    assert!(matches!(
        task::admin_cancel_task(&w.pool, other.id, admin)
            .await
            .unwrap(),
        CancelTaskOutcome::Cancelled
    ));
    assert_eq!(
        task::get_task(&w.pool, other.id)
            .await
            .unwrap()
            .unwrap()
            .cancelled_by,
        Some(format!("admin:{}", admin.0))
    );
    assert!(matches!(
        task::admin_cancel_task(&w.pool, TaskId(uuid::Uuid::new_v4()), admin)
            .await
            .unwrap(),
        CancelTaskOutcome::NotFound
    ));
}

#[tokio::test]
async fn running_task_and_the_budget_follow_the_live_row() {
    let w = world().await;
    let t = created(&w, "echo", "b").await;
    let rt = task::running_task(&w.pool, t.id)
        .await
        .unwrap()
        .expect("running");
    assert_eq!(
        (
            rt.principal,
            rt.capability.as_str(),
            rt.channel_instance.as_str()
        ),
        (w.principal, "echo", "chan-1")
    );
    for n in 1..=3 {
        assert_eq!(
            task::consume_task_budget(&w.pool, t.id, 3).await.unwrap(),
            TaskBudget::Allowed { used: n }
        );
    }
    assert_eq!(
        task::consume_task_budget(&w.pool, t.id, 3).await.unwrap(),
        TaskBudget::Exceeded
    );
    // Another task has its own budget (positive control).
    let u = created(&w, "echo", "u").await;
    assert_eq!(
        task::consume_task_budget(&w.pool, u.id, 3).await.unwrap(),
        TaskBudget::Allowed { used: 1 }
    );
    // Not running => NotRunning, and running_task is None (cancelled, deadline passed).
    task::admin_cancel_task(&w.pool, u.id, w.principal)
        .await
        .unwrap();
    assert!(task::running_task(&w.pool, u.id).await.unwrap().is_none());
    assert_eq!(
        task::consume_task_budget(&w.pool, u.id, 3).await.unwrap(),
        TaskBudget::NotRunning
    );
    let v = created(&w, "echo", "v").await;
    sqlx::query("UPDATE task SET deadline_at = now() - interval '1 second' WHERE id = $1")
        .bind(v.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    assert!(
        task::running_task(&w.pool, v.id).await.unwrap().is_none(),
        "past the deadline is not running even before the sweeper"
    );
    assert_eq!(
        task::consume_task_budget(&w.pool, v.id, 3).await.unwrap(),
        TaskBudget::NotRunning
    );
}

#[tokio::test]
async fn the_sweeper_statements_time_out_only_overdue_tasks_and_cancel_removed_capabilities() {
    let w = world().await;
    let overdue = created(&w, "echo", "overdue").await;
    let fresh = created(&w, "echo", "fresh").await;
    sqlx::query("UPDATE task SET deadline_at = now() - interval '1 minute' WHERE id = $1")
        .bind(overdue.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let ids = task::timeout_overdue(&w.pool, 100).await.unwrap();
    assert_eq!(ids, vec![overdue.id]);
    let o = task::get_task(&w.pool, overdue.id).await.unwrap().unwrap();
    assert_eq!(
        (o.status, o.delivery),
        (TaskStatus::TimedOut, DeliveryStatus::Pending)
    );
    assert_eq!(
        task::get_task(&w.pool, fresh.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        TaskStatus::Running
    );
    assert!(
        task::timeout_overdue(&w.pool, 100)
            .await
            .unwrap()
            .is_empty(),
        "idempotent"
    );
    let audited = |resource: String, reason: &'static str| {
        let pool = w.pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM authz_audit WHERE resource = $1 AND principal IS NULL AND reason = $2")
                .bind(resource).bind(reason).fetch_one(&pool).await.unwrap()
        }
    };
    assert_eq!(
        audited(
            format!("task:{}", overdue.id.0),
            "task timed out: deadline passed"
        )
        .await,
        1,
        "a system timeout is audited (R9)"
    );
    assert_eq!(
        audited(
            format!("task:{}", fresh.id.0),
            "task timed out: deadline passed"
        )
        .await,
        0,
        "and only the overdue one"
    );

    // Capability removal: `echo` has no manifest row in this database => its running tasks are cancelled.
    sqlx::query("INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, uses) VALUES ('kept', $1, 'http://kept/mcp', '{}', '{}', '{\"tasks\": true}')")
        .bind(format!("registry.example/k@sha256:{}", "0".repeat(64))).execute(&w.pool).await.unwrap();
    let kept = created(&w, "kept", "k1").await;
    assert_eq!(
        task::cancel_removed_capabilities(&w.pool, 100)
            .await
            .unwrap(),
        1,
        "only `fresh` (echo)"
    );
    assert_eq!(
        task::get_task(&w.pool, fresh.id)
            .await
            .unwrap()
            .unwrap()
            .cancelled_by
            .as_deref(),
        Some("system:capability_removed")
    );
    assert_eq!(
        task::get_task(&w.pool, kept.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        TaskStatus::Running
    );
    assert_eq!(
        audited(
            format!("task:{}", fresh.id.0),
            "task cancelled by system: capability_removed"
        )
        .await,
        1
    );
    // A manifest that no longer declares `uses.tasks` (E): the same sweep cancels its running tasks, with its own reason.
    sqlx::query("UPDATE capability_manifest SET uses = '{}' WHERE name = 'kept'")
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        task::cancel_removed_capabilities(&w.pool, 100)
            .await
            .unwrap(),
        1,
        "only `kept`, now undeclared"
    );
    let k = task::get_task(&w.pool, kept.id).await.unwrap().unwrap();
    assert_eq!(
        (
            k.status,
            k.cancelled_by.as_deref(),
            k.cancel_reason.as_deref()
        ),
        (
            TaskStatus::Cancelled,
            Some("system:tasks_undeclared"),
            Some("tasks_undeclared")
        )
    );
    assert_eq!(
        audited(
            format!("task:{}", kept.id.0),
            "task cancelled by system: tasks_undeclared"
        )
        .await,
        1
    );
}

#[tokio::test]
async fn a_late_completion_audits_the_system_timeout_and_a_lease_hides_a_started_row_without_counting(
) {
    let w = world().await;
    let late = created(&w, "echo", "late").await;
    sqlx::query("UPDATE task SET deadline_at = now() - interval '1 second' WHERE id = $1")
        .bind(late.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    assert!(matches!(
        task::complete_task(&w.pool, "echo", "late", &json!([]), false)
            .await
            .unwrap(),
        CompleteOutcome::NotRunning
    ));
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = $1 AND principal IS NULL AND reason = 'task timed out: deadline passed'")
        .bind(format!("task:{}", late.id.0)).fetch_one(&w.pool).await.unwrap();
    assert_eq!(n, 1);
    // The lease: a due pending row is leased out of the queue and no attempt is counted.
    let t = created(&w, "echo", "leased").await;
    task::complete_task(&w.pool, "echo", "leased", &json!([]), false)
        .await
        .unwrap();
    assert!(
        task::pending_deliveries(&w.pool, 10)
            .await
            .unwrap()
            .iter()
            .any(|r| r.id == t.id),
        "due before the lease"
    );
    assert!(task::lease_delivery(&w.pool, t.id, 600).await.unwrap());
    assert!(
        task::pending_deliveries(&w.pool, 10)
            .await
            .unwrap()
            .iter()
            .all(|r| r.id != t.id),
        "leased out"
    );
    let r = task::get_task(&w.pool, t.id).await.unwrap().unwrap();
    assert_eq!(r.delivery_attempts, 0, "a lease is not an attempt");
    assert!(r.next_attempt_at.unwrap() > chrono::Utc::now() + chrono::Duration::minutes(9));
    task::mark_undeliverable(&w.pool, t.id, "x").await.unwrap();
    assert!(
        !task::lease_delivery(&w.pool, t.id, 600).await.unwrap(),
        "only a pending row can be leased"
    );
}

#[tokio::test]
async fn inject_result_is_atomic_exactly_once_and_nulls_the_content() {
    let w = world().await;
    created(&w, "echo", "inj").await;
    let row = match task::complete_task(
        &w.pool,
        "echo",
        "inj",
        &json!([{"type":"text","text":"result"}]),
        false,
    )
    .await
    .unwrap()
    {
        CompleteOutcome::Completed(r) => r,
        other => panic!("{other:?}"),
    };
    assert!(row.result_content.is_some());
    let asst = json!([{"type":"tool_use","id":"toolu_task_x","name":"kubeclaw/task_result","input":{"task_id": row.id.0}}]);
    let tool = json!([{"type":"tool_result","tool_use_id":"toolu_task_x","content":"framed","is_error":false}]);
    match task::inject_result(&w.pool, row.id, w.conv, &asst, &tool)
        .await
        .unwrap()
    {
        InjectOutcome::Injected {
            assistant_id,
            tool_id,
        } => assert!(tool_id > assistant_id),
        other => panic!("{other:?}"),
    }
    let after = task::get_task(&w.pool, row.id).await.unwrap().unwrap();
    assert_eq!(after.delivery, DeliveryStatus::Delivered);
    assert!(after.result_content.is_none() && after.delivered_at.is_some());
    assert_eq!(
        after.result_preview.as_deref(),
        Some("result"),
        "the preview stays"
    );
    let roles: Vec<String> =
        sqlx::query_scalar("SELECT role FROM message WHERE conversation_id = $1 ORDER BY id")
            .bind(w.conv.0)
            .fetch_all(&w.pool)
            .await
            .unwrap();
    assert_eq!(
        roles,
        vec!["assistant", "tool"],
        "an assistant tool_use and its tool result, never a user row"
    );
    // Exactly once: the second attempt adds nothing.
    assert!(matches!(
        task::inject_result(&w.pool, row.id, w.conv, &asst, &tool)
            .await
            .unwrap(),
        InjectOutcome::AlreadyHandled
    ));
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM message WHERE conversation_id = $1")
        .bind(w.conv.0)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(n, 2);
    // A different conversation id never matches (the row is bound to its conversation).
    created(&w, "echo", "inj2").await;
    task::complete_task(&w.pool, "echo", "inj2", &json!([]), false)
        .await
        .unwrap();
    let id2 = task::find_by_external_id(&w.pool, "echo", "inj2")
        .await
        .unwrap()
        .unwrap()
        .id;
    let wrong = ConversationId(uuid::Uuid::new_v4());
    assert!(matches!(
        task::inject_result(&w.pool, id2, wrong, &asst, &tool)
            .await
            .unwrap(),
        InjectOutcome::AlreadyHandled
    ));
}

#[tokio::test]
async fn deferral_counts_attempts_backs_off_and_hides_the_row_until_due() {
    let w = world().await;
    created(&w, "echo", "defer").await;
    let row = match task::complete_task(&w.pool, "echo", "defer", &json!([]), false)
        .await
        .unwrap()
    {
        CompleteOutcome::Completed(r) => r,
        other => panic!("{other:?}"),
    };
    assert_eq!(
        task::pending_deliveries(&w.pool, 10).await.unwrap().len(),
        1,
        "due immediately"
    );
    assert_eq!(
        task::defer_delivery(&w.pool, row.id).await.unwrap(),
        Some(1)
    );
    assert!(
        task::pending_deliveries(&w.pool, 10)
            .await
            .unwrap()
            .is_empty(),
        "backed off: not due yet"
    );
    let deferred = task::get_task(&w.pool, row.id).await.unwrap().unwrap();
    let wait = (deferred.next_attempt_at.unwrap() - Utc::now()).num_seconds();
    assert!(
        (3..=6).contains(&wait),
        "first backoff is about 5 s, got {wait}"
    );
    // The unit table of the backoff.
    let secs: Vec<i64> = (0..9).map(task::delivery_backoff_secs).collect();
    assert_eq!(secs, vec![5, 10, 20, 40, 80, 160, 320, 640, 1280]);
    assert_eq!(task::delivery_backoff_secs(10), 1800);
    assert_eq!(task::delivery_backoff_secs(500), 1800);
    // Time passes (the test rewinds the clock column): due again.
    sqlx::query("UPDATE task SET next_attempt_at = now() - interval '1 second' WHERE id = $1")
        .bind(row.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        task::pending_deliveries(&w.pool, 10).await.unwrap().len(),
        1
    );
    // Terminal delivery states leave the queue; each records why.
    assert!(
        task::mark_undeliverable(&w.pool, row.id, "conversation_gone")
            .await
            .unwrap()
    );
    assert!(
        !task::mark_undeliverable(&w.pool, row.id, "again")
            .await
            .unwrap(),
        "only a pending row transitions"
    );
    assert!(!task::mark_refused(&w.pool, row.id, "authorization")
        .await
        .unwrap());
    let end = task::get_task(&w.pool, row.id).await.unwrap().unwrap();
    assert_eq!(
        (end.delivery, end.delivery_reason.as_deref()),
        (DeliveryStatus::Undeliverable, Some("conversation_gone"))
    );
    assert!(task::pending_deliveries(&w.pool, 10)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn notice_claims_and_capability_notifications_are_once_and_bounded() {
    let w = world().await;
    let t = created(&w, "echo", "n").await;
    assert!(task::claim_notice(&w.pool, t.id).await.unwrap());
    assert!(
        !task::claim_notice(&w.pool, t.id).await.unwrap(),
        "claimed exactly once"
    );

    task::admin_cancel_task(&w.pool, t.id, w.principal)
        .await
        .unwrap();
    let ended = created(&w, "echo", "ok").await;
    task::complete_task(&w.pool, "echo", "ok", &json!([]), false)
        .await
        .unwrap();
    let pending = task::pending_capability_notices(&w.pool, 10).await.unwrap();
    assert_eq!(pending.iter().map(|r| r.id).collect::<Vec<_>>(), vec![t.id],
        "a cancelled task is notified; a COMPLETED one never is (positive control: ended is absent)");
    let _ = ended;
    for expected in [1, 2, 3] {
        assert_eq!(
            task::record_capability_notify_failure(&w.pool, t.id)
                .await
                .unwrap(),
            expected
        );
    }
    assert!(
        task::pending_capability_notices(&w.pool, 10)
            .await
            .unwrap()
            .is_empty(),
        "three failures stop it"
    );
    let u = created(&w, "echo", "u").await;
    task::admin_cancel_task(&w.pool, u.id, w.principal)
        .await
        .unwrap();
    assert_eq!(
        task::pending_capability_notices(&w.pool, 10)
            .await
            .unwrap()
            .len(),
        1
    );
    task::mark_capability_notified(&w.pool, u.id).await.unwrap();
    assert!(task::pending_capability_notices(&w.pool, 10)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn list_orders_running_first_and_is_conversation_scoped() {
    let w = world().await;
    let a = created(&w, "echo", "a").await;
    let b = created(&w, "echo", "b").await;
    let c = created(&w, "echo", "c").await;
    task::admin_cancel_task(&w.pool, b.id, w.principal)
        .await
        .unwrap();
    let conv2 = load_or_create_conversation(&w.pool, "chan-1", "c2")
        .await
        .unwrap();
    let mut elsewhere = nt(&w, "echo", "elsewhere");
    elsewhere.conversation_ref = "c2";
    elsewhere.conversation_id = conv2.0;
    task::create_task(&w.pool, &elsewhere).await.unwrap();
    let rows = task::list_conversation_tasks(&w.pool, w.principal, "chan-1", "c1", 51)
        .await
        .unwrap();
    let ids: Vec<_> = rows.iter().map(|r| r.id).collect();
    assert_eq!(
        ids,
        vec![c.id, a.id, b.id],
        "running (newest first) then the cancelled one; no other conversation"
    );
    let admin = task::list_tasks_admin(
        &w.pool,
        Some(w.principal),
        Some(TaskStatus::Running),
        100,
        0,
    )
    .await
    .unwrap();
    assert_eq!(admin.len(), 3, "a, c and the elsewhere task");
    assert!(admin.iter().all(|r| r.username.as_deref() == Some("alice")));
    assert_eq!(
        task::list_tasks_admin(&w.pool, None, None, 2, 2)
            .await
            .unwrap()
            .len(),
        2,
        "offset pages"
    );
}

#[test]
fn the_external_id_validator_matches_the_table_check() {
    for ok in ["a", "Scan-1", "x.y:z_9", &"a".repeat(128)] {
        assert!(task::valid_external_id(ok), "{ok:?}");
    }
    for bad in [
        "",
        ".",
        "..",
        ".x",
        "-x",
        ":x",
        "_x",
        "a/b",
        "a b",
        "é",
        "a\n",
        "a\u{0}",
        &"a".repeat(129),
    ] {
        assert!(!task::valid_external_id(bad), "{bad:?}");
    }
}

#[test]
fn the_external_key_is_ascii_lowercase_and_locale_independent() {
    assert_eq!(task::external_key("Scan-1.X:Y_Z"), "scan-1.x:y_z");
    assert_eq!(task::external_key("scan-1"), task::external_key("SCAN-1"));
    assert_ne!(task::external_key("a"), task::external_key("b"));
}

#[test]
fn status_strings_round_trip_and_unknown_strings_are_none() {
    for s in [
        TaskStatus::Running,
        TaskStatus::Completed,
        TaskStatus::Failed,
        TaskStatus::Cancelled,
        TaskStatus::TimedOut,
    ] {
        assert_eq!(TaskStatus::parse(s.as_str()), Some(s));
    }
    for d in [
        DeliveryStatus::None,
        DeliveryStatus::Pending,
        DeliveryStatus::Delivered,
        DeliveryStatus::Undeliverable,
        DeliveryStatus::Refused,
    ] {
        assert_eq!(DeliveryStatus::parse(d.as_str()), Some(d));
    }
    assert_eq!(
        (
            TaskStatus::parse("RUNNING"),
            TaskStatus::parse(""),
            DeliveryStatus::parse("done")
        ),
        (None, None, None)
    );
}

#[test]
fn the_preview_is_the_first_500_characters_of_the_text_blocks() {
    let long = "é".repeat(600);
    let p = task::preview_of(&json!([
        {"type":"image","data":"AAAA","mimeType":"image/png"},
        {"type":"text","text": long},
        {"type":"text","text":"tail"}
    ]));
    assert_eq!(p.chars().count(), 500);
    assert!(p.chars().all(|c| c == 'é'));
    assert_eq!(task::preview_of(&json!([])), "");
    assert_eq!(task::preview_of(&json!("not an array")), "");
    assert_eq!(
        task::preview_of(&json!([{"type":"text","text":"a"},{"type":"text","text":"b"}])),
        "a\nb"
    );
}

#[tokio::test]
async fn a_duplicate_id_from_another_principal_or_channel_instance_is_in_use() {
    let w = world().await;
    let row = created(&w, "echo", "dup-1").await;
    // Same channel and conversation_ref, ANOTHER PRINCIPAL.
    let bob = PrincipalId(insert_user(&w.pool, "bob", None, "active").await);
    let mut other = nt(&w, "echo", "DUP-1");
    other.principal = bob;
    assert!(matches!(
        task::create_task(&w.pool, &other).await.unwrap(),
        CreateOutcome::InUse
    ));
    // Same principal and conversation_ref on ANOTHER CHANNEL INSTANCE.
    insert_channel(&w.pool, "chan-2", "none").await;
    let conv2 = load_or_create_conversation(&w.pool, "chan-2", "c1")
        .await
        .unwrap();
    let mut other = nt(&w, "echo", "dup-1");
    other.channel_instance = "chan-2";
    other.conversation_id = conv2.0;
    assert!(matches!(
        task::create_task(&w.pool, &other).await.unwrap(),
        CreateOutcome::InUse
    ));
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM task")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(n, 1);
    // Positive control: the owner still gets Existing.
    assert!(matches!(
        task::create_task(&w.pool, &nt(&w, "echo", "dup-1")).await.unwrap(),
        CreateOutcome::Existing(r) if r.id == row.id
    ));
}

#[tokio::test]
async fn the_delivery_queue_read_carries_no_result_content_and_the_content_is_loaded_per_row() {
    let w = world().await;
    created(&w, "echo", "big").await;
    // ~2 MiB of text: the batch read must not carry it.
    let content = json!([{"type": "text", "text": "x".repeat(2 * 1024 * 1024)}]);
    let row = match task::complete_task(&w.pool, "echo", "big", &content, false)
        .await
        .unwrap()
    {
        CompleteOutcome::Completed(r) => r,
        other => panic!("{other:?}"),
    };
    let due = task::pending_deliveries(&w.pool, 10).await.unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].id, row.id);
    assert!(
        due[0].result_content.is_none(),
        "the queue read is metadata only"
    );
    assert_eq!(
        due[0].result_is_error,
        Some(false),
        "the rest of the row is intact"
    );
    // The per-row load returns the content while the row is pending...
    assert_eq!(
        task::load_result_content(&w.pool, row.id).await.unwrap(),
        Some(content.clone())
    );
    // ... and nothing once it is delivered (content nulled) or for an unknown id.
    let a = json!([{"type": "tool_use", "id": "t", "name": "n", "input": {}}]);
    let t = json!([{"type": "tool_result", "tool_use_id": "t", "content": "r"}]);
    assert!(matches!(
        task::inject_result(&w.pool, row.id, w.conv, &a, &t)
            .await
            .unwrap(),
        InjectOutcome::Injected { .. }
    ));
    assert_eq!(
        task::load_result_content(&w.pool, row.id).await.unwrap(),
        None
    );
    assert_eq!(
        task::load_result_content(&w.pool, TaskId(uuid::Uuid::new_v4()))
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn the_service_principal_state_is_read_by_the_capability_name() {
    let w = world().await;
    assert_eq!(
        task::service_principal_state(&w.pool, "echo")
            .await
            .unwrap(),
        None,
        "no svc:echo yet"
    );
    let svc: uuid::Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, kind, status) VALUES ('svc:echo', 'service', 'active') RETURNING id"#,
    )
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(
        task::service_principal_state(&w.pool, "echo")
            .await
            .unwrap(),
        Some(("active".to_string(), 0))
    );
    sqlx::query(r#"UPDATE "user" SET status = 'disabled', token_epoch = 2 WHERE id = $1"#)
        .bind(svc)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        task::service_principal_state(&w.pool, "echo")
            .await
            .unwrap(),
        Some(("disabled".to_string(), 2))
    );
    assert_eq!(
        task::service_principal_state(&w.pool, "other")
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn the_lease_is_a_compare_and_set_on_a_still_due_row() {
    let w = world().await;
    created(&w, "echo", "lease-cas").await;
    let row = match task::complete_task(&w.pool, "echo", "lease-cas", &json!([]), false)
        .await
        .unwrap()
    {
        CompleteOutcome::Completed(r) => r,
        other => panic!("{other:?}"),
    };
    assert!(
        task::lease_delivery(&w.pool, row.id, 600).await.unwrap(),
        "the first worker leases the due row"
    );
    assert!(
        !task::lease_delivery(&w.pool, row.id, 600).await.unwrap(),
        "a worker with a stale batch cannot lease it again: it is no longer due"
    );
    let r = task::get_task(&w.pool, row.id).await.unwrap().unwrap();
    assert_eq!(r.delivery_attempts, 0, "a lease is not an attempt");
}

#[tokio::test]
async fn principal_is_active_reads_the_user_status() {
    let w = world().await;
    assert!(task::principal_is_active(&w.pool, w.principal)
        .await
        .unwrap());
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(w.principal.0)
        .execute(&w.pool)
        .await
        .unwrap();
    assert!(!task::principal_is_active(&w.pool, w.principal)
        .await
        .unwrap());
    assert!(
        !task::principal_is_active(&w.pool, PrincipalId(uuid::Uuid::new_v4()))
            .await
            .unwrap(),
        "an unknown principal is not active"
    );
}

#[tokio::test]
async fn cancel_removed_capabilities_is_batched_and_skips_rows_another_transaction_holds() {
    let w = world().await;
    // No capability manifest exists in this world: every running capability task is orphaned.
    for ext in ["rm-a", "rm-b", "rm-c"] {
        created(&w, "echo", ext).await;
    }
    // A limit bounds one pass; the backlog drains over several.
    assert_eq!(
        task::cancel_removed_capabilities(&w.pool, 2).await.unwrap(),
        2
    );
    // Another transaction holds the last row: the sweep skips it (does not block on it) ...
    let mut tx = w.pool.begin().await.unwrap();
    let held: uuid::Uuid = sqlx::query_scalar(
        "SELECT id FROM task WHERE status = 'running' AND external_id LIKE 'rm-%' FOR UPDATE",
    )
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    let skipped = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        task::cancel_removed_capabilities(&w.pool, 10),
    )
    .await
    .expect("SKIP LOCKED: the sweep does not wait for the held row")
    .unwrap();
    assert_eq!(skipped, 0);
    assert_eq!(
        task::get_task(&w.pool, TaskId(held))
            .await
            .unwrap()
            .unwrap()
            .status,
        TaskStatus::Running
    );
    // ... and takes it once it is free.
    tx.rollback().await.unwrap();
    assert_eq!(
        task::cancel_removed_capabilities(&w.pool, 10)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        task::cancel_removed_capabilities(&w.pool, 10)
            .await
            .unwrap(),
        0
    );
}

/// Final fix H: ONE description rule. For every character below the Rust rule (`valid_description`) and the table
/// CHECK (which spells the same set with explicit ranges, not the locale-dependent `[[:cntrl:]]`) give the SAME
/// verdict; U+2028/U+2029 are the characters the two used to be able to disagree on.
#[tokio::test]
async fn the_description_rule_is_the_same_in_rust_and_in_the_table_check() {
    let w = world().await;
    let cases: &[(char, bool)] = &[
        ('a', true),
        ('é', true),
        ('\u{a0}', true),   // no-break space: not a control character
        ('\u{200b}', true), // zero-width space
        ('\t', false),
        ('\n', false),
        ('\u{1f}', false),
        ('\u{7f}', false),
        ('\u{85}', false), // NEL: Cc
        ('\u{9f}', false),
        ('\u{2028}', false), // line separator: Zl, not Cc
        ('\u{2029}', false), // paragraph separator: Zp, not Cc
    ];
    for (i, (c, ok)) in cases.iter().enumerate() {
        let d = format!("scan {c} done");
        assert_eq!(
            task::valid_description(&d),
            *ok,
            "Rust verdict for U+{:04X}",
            *c as u32
        );
        let ext = format!("desc-{i}");
        let res = sqlx::query(
            "INSERT INTO task (source, capability, external_id, external_key, principal, channel_instance_id, \
                               conversation_ref, origin_turn_id, description, deadline_at) \
             VALUES ('capability', 'echo', $1, $1, $2, 'chan-1', 'c1', 't', $3, now() + interval '1 hour')",
        )
        .bind(&ext)
        .bind(w.principal.0)
        .bind(&d)
        .execute(&w.pool)
        .await;
        assert_eq!(
            res.is_ok(),
            *ok,
            "table CHECK verdict for U+{:04X}: {res:?}",
            *c as u32
        );
    }
}

/// Final fix H: the notification index holds only rows that can still notify (attempts below the cap).
#[tokio::test]
async fn the_capability_notice_index_excludes_rows_whose_attempts_are_spent() {
    let w = world().await;
    let def: String = sqlx::query_scalar(
        "SELECT indexdef FROM pg_indexes WHERE indexname = 'task_cap_notify_idx'",
    )
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert!(
        def.contains("cap_notify_attempts < 3"),
        "the predicate must exclude spent rows: {def}"
    );
    assert_eq!(task::MAX_CAP_NOTIFY_ATTEMPTS, 3, "the literal in the index");
}

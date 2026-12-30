use chrono::Utc;
use kubeclaw_store::conversation::{load_or_create_conversation, ConversationId};
use kubeclaw_store::task::{
    self, CancelTaskOutcome, CompleteOutcome, CreateOutcome, DeliveryStatus, InjectOutcome,
    NewTask, ResultFiltered, TaskBudget, TaskId, TaskStatus, MAX_RUNNING_TASKS_PER_PRINCIPAL,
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
        scope_from: None,
        budget: None,
        max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
        chain_depth: 0,
        source: "capability",
        id: None,
        global_cap: None,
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
        origin_tool: None,
        parent: None,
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
    assert!(
        task::find_by_external_id(&w.pool, "capability", "echo", "sCaN-1")
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        task::find_by_external_id(&w.pool, "capability", "nobody", "scan-1")
            .await
            .unwrap()
            .is_none()
    );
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
                scope_from: None,
                budget: None,
                max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
                chain_depth: 0,
                source: "capability",
                id: None,
                global_cap: None,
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
                origin_tool: None,
                parent: None,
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
            "capability",
            "echo",
            "t-0",
            &json!([{"type":"text","text":"x"}]),
            false
        , task::ResultFiltered::None)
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
    match task::complete_task(&w.pool, "capability", "echo", "A", &first, false, task::ResultFiltered::None)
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
        "capability",
        "echo",
        "a",
        &json!([{"type":"text","text":"SECOND"}]),
        true,
        task::ResultFiltered::None,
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
    match task::complete_task(&w.pool, "capability", "echo", "b", &first, true, task::ResultFiltered::None)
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
        task::complete_task(&w.pool, "capability", "echo", "c", &first, false, task::ResultFiltered::None)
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
        task::complete_task(&w.pool, "capability", "echo", "d", &first, false, task::ResultFiltered::None)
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
        task::complete_task(&w.pool, "capability", "other", "e", &first, false, task::ResultFiltered::None)
            .await
            .unwrap(),
        CompleteOutcome::NotFound
    ));
    assert!(matches!(
        task::complete_task(&w.pool, "capability", "echo", "never", &first, false, task::ResultFiltered::None)
            .await
            .unwrap(),
        CompleteOutcome::NotFound
    ));
    assert!(matches!(
        task::complete_task(&w.pool, "capability", "echo", "e", &first, false, task::ResultFiltered::None)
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
    let row = match task::complete_task(&w.pool, "capability", "echo", "nul", &content, false, task::ResultFiltered::None)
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
        "capability",
        "echo",
        "done",
        &json!([{"type":"text","text":"r"}]),
        false,
        task::ResultFiltered::None,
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
async fn task_budget_remaining_reads_without_consuming_and_agrees_with_the_charge() {
    let w = world().await;
    let t = created(&w, "echo", "rem").await;
    for _ in 0..3 {
        assert_eq!(
            task::task_budget_remaining(&w.pool, t.id, 2).await.unwrap(),
            TaskBudget::Allowed { used: 0 },
            "a read does not consume"
        );
    }
    task::consume_task_budget(&w.pool, t.id, 2).await.unwrap();
    assert_eq!(
        task::task_budget_remaining(&w.pool, t.id, 2).await.unwrap(),
        TaskBudget::Allowed { used: 1 }
    );
    task::consume_task_budget(&w.pool, t.id, 2).await.unwrap();
    assert_eq!(
        task::task_budget_remaining(&w.pool, t.id, 2).await.unwrap(),
        TaskBudget::Exceeded
    );
    assert_eq!(
        task::consume_task_budget(&w.pool, t.id, 2).await.unwrap(),
        TaskBudget::Exceeded
    );
    task::admin_cancel_task(&w.pool, t.id, w.principal).await.unwrap();
    assert_eq!(
        task::task_budget_remaining(&w.pool, t.id, 2).await.unwrap(),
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
        task::complete_task(&w.pool, "capability", "echo", "late", &json!([]), false, task::ResultFiltered::None)
            .await
            .unwrap(),
        CompleteOutcome::NotRunning
    ));
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = $1 AND principal IS NULL AND reason = 'task timed out: deadline passed'")
        .bind(format!("task:{}", late.id.0)).fetch_one(&w.pool).await.unwrap();
    assert_eq!(n, 1);
    // The lease: a due pending row is leased out of the queue and no attempt is counted.
    let t = created(&w, "echo", "leased").await;
    task::complete_task(&w.pool, "capability", "echo", "leased", &json!([]), false, task::ResultFiltered::None)
        .await
        .unwrap();
    assert!(
        task::pending_deliveries(&w.pool, 10, None)
            .await
            .unwrap()
            .iter()
            .any(|r| r.id == t.id),
        "due before the lease"
    );
    assert!(task::lease_delivery(&w.pool, t.id, 600).await.unwrap());
    assert!(
        task::pending_deliveries(&w.pool, 10, None)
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
async fn inject_result_records_the_resume_state_in_its_transaction_and_nothing_on_already_handled() {
    use kubeclaw_store::turn::{
        get, insert_running, NewTurn, ResumePhase, TurnKind, TurnLink,
    };
    let w = world().await;
    let mut conn = w.pool.acquire().await.unwrap();
    let mut turns = Vec::new();
    for _ in 0..2 {
        let id = uuid::Uuid::new_v4();
        let row = NewTurn {
            id,
            kind: TurnKind::TaskResult,
            channel_instance_id: "chan-1".into(),
            // One running row per conversation key (migration 0114).
            conversation_ref: format!("c1-{id}"),
            principal_id: w.principal.0,
            conversation_id: Some(w.conv.0),
            source_ref: None,
            payload: None,
            owner: uuid::Uuid::from_u128(1),
            lease: std::time::Duration::from_secs(60),
            resume: None,
            admitted_by: None,
            owner_subject: None,
        };
        insert_running(&mut conn, &row).await.unwrap();
        turns.push(id);
    }
    drop(conn);
    created(&w, "echo", "inj-resume").await;
    let row = match task::complete_task(
        &w.pool,
        "capability",
        "echo",
        "inj-resume",
        &json!([{"type":"text","text":"result"}]),
        false,
        task::ResultFiltered::None,
    )
    .await
    .unwrap()
    {
        CompleteOutcome::Completed(r) => r,
        other => panic!("{other:?}"),
    };
    let asst = json!([{"type":"tool_use","id":"toolu_task_r","name":"kubeclaw/task_result","input":{"task_id": row.id.0}}]);
    let tool = json!([{"type":"tool_result","tool_use_id":"toolu_task_r","content":"framed","is_error":false}]);
    let link = |id| TurnLink { id, kind: TurnKind::TaskResult, started_via: None, owner: uuid::Uuid::from_u128(1), execution: 0 };
    let InjectOutcome::Injected { tool_id, .. } =
        task::inject_result(&w.pool, row.id, w.conv, &asst, &tool, None, Some(link(turns[0])))
            .await
            .unwrap()
    else {
        panic!("expected Injected")
    };
    let rec = get(&w.pool, turns[0]).await.unwrap().unwrap().resume_record().unwrap();
    assert_eq!(rec.phase, ResumePhase::Input);
    assert_eq!(
        (rec.input_last_id, rec.task_ids, rec.group_id, rec.user_message_id),
        (Some(tool_id), vec![row.id.0], None, None)
    );
    // A second injection of the same task is AlreadyHandled: the second turn's record stays unwritten.
    assert!(matches!(
        task::inject_result(&w.pool, row.id, w.conv, &asst, &tool, None, Some(link(turns[1])))
            .await
            .unwrap(),
        InjectOutcome::AlreadyHandled
    ));
    assert!(get(&w.pool, turns[1]).await.unwrap().unwrap().resume.is_none());
}

#[tokio::test]
async fn inject_result_is_atomic_exactly_once_and_nulls_the_content() {
    let w = world().await;
    created(&w, "echo", "inj").await;
    let row = match task::complete_task(
        &w.pool,
        "capability",
        "echo",
        "inj",
        &json!([{"type":"text","text":"result"}]),
        false,
        task::ResultFiltered::None,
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
    match task::inject_result(&w.pool, row.id, w.conv, &asst, &tool, None, None)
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
        task::inject_result(&w.pool, row.id, w.conv, &asst, &tool, None, None)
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
    task::complete_task(&w.pool, "capability", "echo", "inj2", &json!([]), false, task::ResultFiltered::None)
        .await
        .unwrap();
    let id2 = task::find_by_external_id(&w.pool, "capability", "echo", "inj2")
        .await
        .unwrap()
        .unwrap()
        .id;
    let wrong = ConversationId(uuid::Uuid::new_v4());
    assert!(matches!(
        task::inject_result(&w.pool, id2, wrong, &asst, &tool, None, None)
            .await
            .unwrap(),
        InjectOutcome::AlreadyHandled
    ));
}

#[tokio::test]
async fn deferral_counts_attempts_backs_off_and_hides_the_row_until_due() {
    let w = world().await;
    created(&w, "echo", "defer").await;
    let row = match task::complete_task(&w.pool, "capability", "echo", "defer", &json!([]), false, task::ResultFiltered::None)
        .await
        .unwrap()
    {
        CompleteOutcome::Completed(r) => r,
        other => panic!("{other:?}"),
    };
    assert_eq!(
        task::pending_deliveries(&w.pool, 10, None).await.unwrap().len(),
        1,
        "due immediately"
    );
    assert_eq!(
        task::defer_delivery(&w.pool, row.id).await.unwrap(),
        Some(1)
    );
    assert!(
        task::pending_deliveries(&w.pool, 10, None)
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
        task::pending_deliveries(&w.pool, 10, None).await.unwrap().len(),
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
    assert!(task::pending_deliveries(&w.pool, 10, None)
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
    task::complete_task(&w.pool, "capability", "echo", "ok", &json!([]), false, task::ResultFiltered::None)
        .await
        .unwrap();
    let pending = task::pending_capability_notices(&w.pool, 10).await.unwrap();
    assert_eq!(pending.iter().map(|r| r.id).collect::<Vec<_>>(), vec![t.id],
        "a cancelled task is notified; a COMPLETED one never is (positive control: ended is absent)");
    let _ = ended;
    assert_eq!(
        task::record_capability_notify_failure(&w.pool, t.id, 60)
            .await
            .unwrap(),
        1
    );
    assert!(
        task::pending_capability_notices(&w.pool, 10)
            .await
            .unwrap()
            .is_empty(),
        "a failure pushes the row out of the due set until its next_at"
    );
    sqlx::query("UPDATE task SET cap_notify_next_at = now() - interval '1 second' WHERE id = $1")
        .bind(t.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        task::pending_capability_notices(&w.pool, 10)
            .await
            .unwrap()
            .len(),
        1,
        "positive control: a next_at in the past is due again"
    );
    assert!(task::mark_capability_notified(&w.pool, t.id).await.unwrap());
    assert!(!task::mark_capability_notified(&w.pool, t.id).await.unwrap(), "a second close changes nothing");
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
    assert!(task::mark_capability_notified(&w.pool, u.id).await.unwrap());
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
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(admin.len(), 3, "a, c and the elsewhere task");
    assert!(admin.iter().all(|r| r.username.as_deref() == Some("alice")));
    // Exact keyset order, newest first: elsewhere, c, b, a.
    let elsewhere_id = task::list_tasks_admin(&w.pool, None, None, 100, None, None, None, None)
        .await
        .unwrap()
        .iter()
        .find(|r| r.external_id == "elsewhere")
        .unwrap()
        .id;
    let expected = vec![elsewhere_id, c.id, b.id, a.id];
    let all: Vec<_> = task::list_tasks_admin(&w.pool, None, None, 100, None, None, None, None)
        .await
        .unwrap()
        .iter()
        .map(|r| r.id)
        .collect();
    assert_eq!(all, expected);
    let first = task::list_tasks_admin(&w.pool, None, None, 2, None, None, None, None)
        .await
        .unwrap();
    assert_eq!(
        first.iter().map(|r| r.id).collect::<Vec<_>>(),
        expected[..2]
    );
    let rest = task::list_tasks_admin(
        &w.pool,
        None,
        None,
        100,
        Some((first[1].created_at, first[1].id.0)),
        None,
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(rest.iter().map(|r| r.id).collect::<Vec<_>>(), expected[2..]);

    // Tie-break: with identical `created_at` the id decides, and paging by 1 still yields each row once.
    sqlx::query("UPDATE task SET created_at = '2026-01-01T00:00:00Z', deadline_at = '2026-01-01T01:00:00Z'")
        .execute(&w.pool)
        .await
        .unwrap();
    let mut tied = expected.clone();
    tied.sort_by_key(|id| std::cmp::Reverse(id.0));
    let mut seen = Vec::new();
    let mut after = None;
    loop {
        let page = task::list_tasks_admin(&w.pool, None, None, 1, after, None, None, None)
            .await
            .unwrap();
        let Some(row) = page.first() else { break };
        after = Some((row.created_at, row.id.0));
        seen.push(row.id);
    }
    assert_eq!(
        seen, tied,
        "equal timestamps: each row once, ordered by id descending"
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
    let row = match task::complete_task(&w.pool, "capability", "echo", "big", &content, false, task::ResultFiltered::None)
        .await
        .unwrap()
    {
        CompleteOutcome::Completed(r) => r,
        other => panic!("{other:?}"),
    };
    let due = task::pending_deliveries(&w.pool, 10, None).await.unwrap();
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
        task::inject_result(&w.pool, row.id, w.conv, &a, &t, None, None)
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
    let row = match task::complete_task(
        &w.pool,
        "capability",
        "echo",
        "lease-cas",
        &json!([]),
        false,
        task::ResultFiltered::None,
    )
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

/// The notification index holds only undelivered rows; the attempts count no longer shrinks it.
#[tokio::test]
async fn the_capability_notice_index_holds_only_undelivered_rows() {
    let w = world().await;
    let def: String = sqlx::query_scalar(
        "SELECT indexdef FROM pg_indexes WHERE indexname = 'task_cap_notify_idx'",
    )
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert!(def.contains("cap_notified_at IS NULL"), "{def}");
    assert!(!def.contains("cap_notify_attempts"), "{def}");
}
use std::sync::Arc;

async fn user(w: &World, name: &str) -> PrincipalId {
    PrincipalId(insert_user(&w.pool, name, None, "active").await)
}

fn jnt<'a>(
    w: &'a World,
    principal: PrincipalId,
    id: uuid::Uuid,
    ext: &'a str,
    tool: &'a str,
    cap: i64,
    refuse: Option<&'static str>,
) -> NewTask<'a> {
    NewTask {
        scope_from: None,
        budget: None,
        max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
        chain_depth: 0,
        source: "job",
        id: Some(id),
        global_cap: Some(cap),
        capability: tool,
        external_id: ext,
        principal,
        channel_instance: &w.channel,
        conversation_ref: "c1",
        conversation_id: w.conv.0,
        origin_turn_id: "turn-1",
        description: "background tool slow",
        deadline_seconds: 3600,
        refuse,
        origin_tool: None,
        parent: None,
    }
}

async fn job_with(
    w: &World,
    principal: PrincipalId,
    tool: &str,
    cap: i64,
    refuse: Option<&'static str>,
) -> CreateOutcome {
    let id = uuid::Uuid::new_v4();
    let ext = task::job_external_id(id);
    task::create_task(&w.pool, &jnt(w, principal, id, &ext, tool, cap, refuse))
        .await
        .unwrap()
}

async fn job(w: &World, principal: PrincipalId, tool: &str, cap: i64) -> CreateOutcome {
    job_with(w, principal, tool, cap, None).await
}

async fn job_row(w: &World, tool: &str) -> task::TaskRow {
    match job(w, w.principal, tool, 1000).await {
        CreateOutcome::Created(r) => r,
        other => panic!("{other:?}"),
    }
}

async fn count_rows(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM task")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn reaped(pool: &PgPool, id: TaskId) -> bool {
    sqlx::query_scalar("SELECT job_reaped_at IS NOT NULL FROM task WHERE id = $1")
        .bind(id.0)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn end_job(pool: &PgPool, id: TaskId) {
    sqlx::query("UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'system:test', cancel_reason = 't' WHERE id = $1")
        .bind(id.0)
        .execute(pool)
        .await
        .unwrap();
}

#[test]
fn via_label_and_the_job_key_helpers_are_the_spec_strings() {
    assert_eq!(task::via_label("job", "scan"), "tool:scan");
    assert_eq!(task::via_label("capability", "scan"), "capability:scan");
    assert_eq!(task::via_label("anything-else", "scan"), "capability:scan");
    let id = uuid::Uuid::parse_str("0b0f6a52-1111-4222-8333-444455556666").unwrap();
    assert_eq!(
        task::job_external_id(id),
        "job:0b0f6a52-1111-4222-8333-444455556666"
    );
    assert!(
        task::valid_external_id(&task::job_external_id(id)),
        "a job key passes the shared id validator"
    );
    assert_eq!(task::JOB_KEY_PREFIX, "job:");
}

#[tokio::test]
async fn job_rows_live_in_their_own_key_space_and_every_lookup_is_source_qualified() {
    let w = world().await;
    // A capability and a tool share the NAME `slow`.
    let cap_row = created(&w, "slow", "scan-1").await;
    let CreateOutcome::Created(j) = job(&w, w.principal, "slow", 32).await else {
        panic!("job not created")
    };
    assert_eq!((j.source.as_str(), j.capability.as_str()), ("job", "slow"));
    assert_eq!(j.external_id, task::job_external_id(j.id.0));
    assert_eq!(j.status, TaskStatus::Running);
    assert!(j.deadline_at > Utc::now() + chrono::Duration::minutes(59));
    assert!(!reaped(&w.pool, j.id).await, "a live job row is not reaped");

    let find = |src: &'static str, ext: String| {
        let pool = w.pool.clone();
        async move {
            task::find_by_external_id(&pool, src, "slow", &ext)
                .await
                .unwrap()
        }
    };
    assert!(find("job", j.external_id.clone()).await.is_some());
    assert!(
        find("capability", j.external_id.clone()).await.is_none(),
        "a job key is invisible to the capability source"
    );
    assert!(
        find("job", "scan-1".into()).await.is_none(),
        "a capability key is invisible to the job source"
    );
    assert!(
        find("capability", "scan-1".into()).await.is_some(),
        "positive control"
    );

    // Completing through the WRONG source touches nothing.
    let content = json!([{"type": "text", "text": "x"}]);
    assert!(matches!(
        task::complete_task(
            &w.pool,
            "capability",
            "slow",
            &j.external_id,
            &content,
            false
        , task::ResultFiltered::None)
        .await
        .unwrap(),
        CompleteOutcome::NotFound
    ));
    assert_eq!(
        task::get_task(&w.pool, j.id).await.unwrap().unwrap().status,
        TaskStatus::Running
    );
    assert!(matches!(
        task::complete_task(&w.pool, "job", "slow", "scan-1", &content, false, task::ResultFiltered::None)
            .await
            .unwrap(),
        CompleteOutcome::NotFound
    ));
    assert_eq!(
        task::get_task(&w.pool, cap_row.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        TaskStatus::Running
    );
    // Positive control: the right source completes it.
    assert!(matches!(
        task::complete_task(&w.pool, "job", "slow", &j.external_id, &content, false, task::ResultFiltered::None)
            .await
            .unwrap(),
        CompleteOutcome::Completed(_)
    ));
    // The duplicate lookup inside create_task is qualified too: a capability create reusing the job's key is NOT
    // an Existing/InUse hit against the job row (it is refused by the table CHECK as an error instead).
    let mut clash = nt(&w, "slow", "scan-2");
    clash.external_id = &j.external_id;
    assert!(
        task::create_task(&w.pool, &clash).await.is_err(),
        "the reserved prefix is refused by the CHECK, not matched"
    );
}

#[tokio::test]
async fn the_global_cap_counts_running_job_rows_in_the_database_and_refuses_at_the_cap_without_a_row(
) {
    let w = world().await;
    let (a, b, c, d) = (
        w.principal,
        user(&w, "b").await,
        user(&w, "c").await,
        user(&w, "d").await,
    );
    created(&w, "echo", "cap-1").await; // capability tasks never count against the job cap
    assert!(matches!(
        job(&w, a, "slow", 2).await,
        CreateOutcome::Created(_)
    ));
    assert!(matches!(
        job(&w, b, "slow", 2).await,
        CreateOutcome::Created(_)
    ));
    let before = count_rows(&w.pool).await;
    assert!(
        matches!(job(&w, c, "slow", 2).await, CreateOutcome::CapacityReached),
        "count == cap refuses"
    );
    assert_eq!(
        count_rows(&w.pool).await,
        before,
        "CapacityReached writes NO row (no born-cancelled row)"
    );
    // Positive control: identical state, cap 3 admits.
    let third = match job(&w, c, "slow", 3).await {
        CreateOutcome::Created(r) => r,
        other => panic!("{other:?}"),
    };
    // Ending one running job frees a slot.
    assert!(matches!(
        job(&w, d, "slow", 3).await,
        CreateOutcome::CapacityReached
    ));
    end_job(&w.pool, third.id).await;
    assert!(matches!(
        job(&w, d, "slow", 3).await,
        CreateOutcome::Created(_)
    ));
}

#[tokio::test]
async fn a_refused_job_is_born_cancelled_and_born_reaped_and_skips_the_cap() {
    let w = world().await;
    let (b, c) = (user(&w, "b").await, user(&w, "c").await);
    assert!(matches!(
        job(&w, w.principal, "slow", 1).await,
        CreateOutcome::Created(_)
    ));
    // At the cap, a quota-refused create is still a born-cancelled row (the refusal wins; the cap is not consulted).
    match job_with(&w, b, "slow", 1, Some("quota")).await {
        CreateOutcome::Refused { row, reason } => {
            assert_eq!(reason, "quota");
            assert_eq!(row.status, TaskStatus::Cancelled);
            assert_eq!(row.cancelled_by.as_deref(), Some("system:quota"));
            assert!(
                reaped(&w.pool, row.id).await,
                "no Job ever existed: born reaped (SD8)"
            );
        }
        other => panic!("{other:?}"),
    }
    // Control: the same state without a refusal is CapacityReached.
    assert!(matches!(
        job(&w, c, "slow", 1).await,
        CreateOutcome::CapacityReached
    ));
    // The per-principal cap counts BOTH sources: 19 capability + 1 job running, the next job is task_limit.
    let p = user(&w, "p").await;
    for i in 0..(MAX_RUNNING_TASKS_PER_PRINCIPAL - 1) {
        let mut n = nt(&w, "echo", "unused");
        let ext = format!("p-{i}");
        n.external_id = &ext;
        n.principal = p;
        assert!(matches!(
            task::create_task(&w.pool, &n).await.unwrap(),
            CreateOutcome::Created(_)
        ));
    }
    assert!(
        matches!(job(&w, p, "slow", 1000).await, CreateOutcome::Created(_)),
        "the 20th running task"
    );
    match job(&w, p, "slow", 1000).await {
        CreateOutcome::Refused { row, reason } => {
            assert_eq!(reason, "task_limit");
            assert!(reaped(&w.pool, row.id).await);
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_job_starts_across_principals_never_exceed_the_global_cap() {
    // DISTINCT principals: the per-principal advisory lock would serialise a single principal and hide a missing
    // global lock. Barrier-driven, repeated.
    let w = world().await;
    let mut principals = vec![w.principal];
    for i in 1..8 {
        principals.push(user(&w, &format!("p{i}")).await);
    }
    for round in 0..3 {
        let barrier = Arc::new(tokio::sync::Barrier::new(principals.len()));
        let mut handles = Vec::new();
        for p in principals.clone() {
            let (pool, barrier, channel, conv) =
                (w.pool.clone(), barrier.clone(), w.channel.clone(), w.conv.0);
            handles.push(tokio::spawn(async move {
                let id = uuid::Uuid::new_v4();
                let ext = task::job_external_id(id);
                let new = NewTask {
                    scope_from: None,
                    budget: None,
                    max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
                    chain_depth: 0,
                    source: "job",
                    id: Some(id),
                    global_cap: Some(3),
                    capability: "slow",
                    external_id: &ext,
                    principal: p,
                    channel_instance: &channel,
                    conversation_ref: "c1",
                    conversation_id: conv,
                    origin_turn_id: "turn-1",
                    description: "background tool slow",
                    deadline_seconds: 3600,
                    refuse: None,
                    origin_tool: None,
                    parent: None,
                };
                barrier.wait().await;
                task::create_task(&pool, &new).await.unwrap()
            }));
        }
        let (mut created, mut capped) = (0, 0);
        for h in handles {
            match h.await.unwrap() {
                CreateOutcome::Created(_) => created += 1,
                CreateOutcome::CapacityReached => capped += 1,
                other => panic!("{other:?}"),
            }
        }
        assert_eq!((created, capped), (3, 5), "round {round}");
        let running: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM task WHERE source = 'job' AND status = 'running'",
        )
        .fetch_one(&w.pool)
        .await
        .unwrap();
        assert_eq!(running, 3, "round {round}");
        sqlx::query("DELETE FROM task WHERE source = 'job'")
            .execute(&w.pool)
            .await
            .unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_job_create_and_a_capability_create_for_one_principal_never_deadlock() {
    let w = world().await;
    let run = async {
        for i in 0..50 {
            let barrier = Arc::new(tokio::sync::Barrier::new(2));
            let (p1, c1) = (w.pool.clone(), w.channel.clone());
            let (p2, c2) = (w.pool.clone(), w.channel.clone());
            let (b1, b2) = (barrier.clone(), barrier);
            let (principal, conv) = (w.principal, w.conv.0);
            let j = tokio::spawn(async move {
                let id = uuid::Uuid::new_v4();
                let ext = task::job_external_id(id);
                let new = NewTask {
                    scope_from: None,
                    budget: None,
                    max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
                    chain_depth: 0,
                    source: "job",
                    id: Some(id),
                    global_cap: Some(1000),
                    capability: "slow",
                    external_id: &ext,
                    principal,
                    channel_instance: &c1,
                    conversation_ref: "c1",
                    conversation_id: conv,
                    origin_turn_id: "t",
                    description: "d",
                    deadline_seconds: 60,
                    refuse: None,
                    origin_tool: None,
                    parent: None,
                };
                b1.wait().await;
                task::create_task(&p1, &new).await.unwrap()
            });
            let c = tokio::spawn(async move {
                let ext = format!("lock-{i}");
                let new = NewTask {
                    scope_from: None,
                    budget: None,
                    max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
                    chain_depth: 0,
                    source: "capability",
                    id: None,
                    global_cap: None,
                    capability: "echo",
                    external_id: &ext,
                    principal,
                    channel_instance: &c2,
                    conversation_ref: "c1",
                    conversation_id: conv,
                    origin_turn_id: "t",
                    description: "d",
                    deadline_seconds: 60,
                    refuse: None,
                    origin_tool: None,
                    parent: None,
                };
                b2.wait().await;
                task::create_task(&p2, &new).await.unwrap()
            });
            assert!(matches!(j.await.unwrap(), CreateOutcome::Created(_)));
            assert!(matches!(c.await.unwrap(), CreateOutcome::Created(_)));
            sqlx::query("DELETE FROM task")
                .execute(&w.pool)
                .await
                .unwrap();
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), run)
        .await
        .expect("the fixed lock order (principal, then global) never deadlocks");
}

#[tokio::test]
async fn the_audit_via_follows_the_row_s_source_in_timeouts_and_late_completions() {
    let w = world().await;
    let CreateOutcome::Created(j1) = job(&w, w.principal, "slow", 32).await else {
        panic!()
    };
    let c1 = created(&w, "slow", "cap-t").await;
    sqlx::query("UPDATE task SET deadline_at = now() - interval '1 second' WHERE id = ANY($1)")
        .bind(vec![j1.id.0, c1.id.0])
        .execute(&w.pool)
        .await
        .unwrap();
    let ids = task::timeout_overdue(&w.pool, 10).await.unwrap();
    assert_eq!(ids.len(), 2);
    let via = |id: TaskId| {
        let pool = w.pool.clone();
        async move {
            sqlx::query_scalar::<_, Option<String>>(
                "SELECT via FROM authz_audit WHERE resource = $1",
            )
            .bind(format!("task:{}", id.0))
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    assert_eq!(via(j1.id).await.as_deref(), Some("tool:slow"));
    assert_eq!(
        via(c1.id).await.as_deref(),
        Some("capability:slow"),
        "positive control"
    );
    // A late completion (running row past its deadline) audits the same way.
    let CreateOutcome::Created(j2) = job(&w, w.principal, "slow", 32).await else {
        panic!()
    };
    let c2 = created(&w, "slow", "cap-late").await;
    sqlx::query("UPDATE task SET deadline_at = now() - interval '1 second' WHERE id = ANY($1)")
        .bind(vec![j2.id.0, c2.id.0])
        .execute(&w.pool)
        .await
        .unwrap();
    let content = json!([{"type": "text", "text": "late"}]);
    assert!(matches!(
        task::complete_task(&w.pool, "job", "slow", &j2.external_id, &content, false, task::ResultFiltered::None)
            .await
            .unwrap(),
        CompleteOutcome::NotRunning
    ));
    assert!(matches!(
        task::complete_task(&w.pool, "capability", "slow", "cap-late", &content, false, task::ResultFiltered::None)
            .await
            .unwrap(),
        CompleteOutcome::NotRunning
    ));
    assert_eq!(via(j2.id).await.as_deref(), Some("tool:slow"));
    assert_eq!(via(c2.id).await.as_deref(), Some("capability:slow"));
}

#[tokio::test]
async fn running_task_carries_the_source_and_the_job_row_lists_follow_the_reaper_contract() {
    let w = world().await;
    let CreateOutcome::Created(j) = job(&w, w.principal, "slow", 32).await else {
        panic!()
    };
    let cap = created(&w, "slow", "cap-1").await;
    assert_eq!(
        task::running_task(&w.pool, j.id)
            .await
            .unwrap()
            .unwrap()
            .source,
        "job"
    );
    assert_eq!(
        task::running_task(&w.pool, cap.id)
            .await
            .unwrap()
            .unwrap()
            .source,
        "capability"
    );

    // running_job_rows: only running JOB rows, oldest first.
    let rows = task::running_job_rows(&w.pool, 100).await.unwrap();
    assert_eq!(rows.iter().map(|r| r.id).collect::<Vec<_>>(), vec![j.id]);
    let CreateOutcome::Created(j2) = job(&w, w.principal, "slow", 32).await else {
        panic!()
    };
    let ids: Vec<_> = task::running_job_rows(&w.pool, 100)
        .await
        .unwrap()
        .iter()
        .map(|r| r.id)
        .collect();
    assert_eq!(ids, vec![j.id, j2.id]);
    assert_eq!(
        task::running_job_rows(&w.pool, 1).await.unwrap().len(),
        1,
        "the limit is honoured"
    );

    // unreaped_job_rows: terminal job rows with job_reaped_at NULL, never a capability row, never a running row.
    assert!(task::unreaped_job_rows(&w.pool, 50)
        .await
        .unwrap()
        .is_empty());
    end_job(&w.pool, j.id).await;
    sqlx::query("UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'system:t', cancel_reason = 't' WHERE id = $1")
        .bind(cap.id.0).execute(&w.pool).await.unwrap();
    let un = task::unreaped_job_rows(&w.pool, 50).await.unwrap();
    assert_eq!(
        un.iter().map(|r| r.id).collect::<Vec<_>>(),
        vec![j.id],
        "only the terminal JOB row"
    );
    assert!(
        un[0].result_content.is_none(),
        "the reaper list never loads result content"
    );
    // mark_job_reaped: true once, false after (idempotent), never on a running row.
    assert!(task::mark_job_reaped(&w.pool, j.id).await.unwrap());
    assert!(!task::mark_job_reaped(&w.pool, j.id).await.unwrap());
    assert!(
        !task::mark_job_reaped(&w.pool, j2.id).await.unwrap(),
        "a running job is not reaped"
    );
    assert!(task::unreaped_job_rows(&w.pool, 50)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn cancel_removed_tools_cancels_only_job_rows_whose_tool_or_declaration_is_gone() {
    let w = world().await;
    let ins = |name: &'static str, bg: Option<i32>| {
        let pool = w.pool.clone();
        async move {
            sqlx::query(
                "INSERT INTO tool_manifest (name, image, description, args_json_schema, credentials, resources, \
                 timeout_seconds, needs_workspace, background_deadline_seconds) \
                 VALUES ($1, $2, 'd', '{}'::jsonb, '{}', '{}'::jsonb, 30, false, $3)",
            )
            .bind(name).bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64))).bind(bg)
            .execute(&pool).await.unwrap();
        }
    };
    ins("kept", Some(60)).await;
    ins("foreground_now", None).await;
    let kept = job_row(&w, "kept").await;
    let undeclared = job_row(&w, "foreground_now").await;
    let gone = job_row(&w, "deleted_tool").await;
    let cap = created(&w, "deleted_tool", "cap-1").await; // a capability task of the same NAME: untouched

    assert_eq!(task::cancel_removed_tools(&w.pool, 100).await.unwrap(), 2);
    let get = |id: TaskId| {
        let pool = w.pool.clone();
        async move { task::get_task(&pool, id).await.unwrap().unwrap() }
    };
    assert_eq!(
        get(kept.id).await.status,
        TaskStatus::Running,
        "positive control: a declared tool's job survives"
    );
    assert_eq!(
        get(cap.id).await.status,
        TaskStatus::Running,
        "capability rows are never touched"
    );
    let u = get(undeclared.id).await;
    assert_eq!(
        (u.status, u.cancelled_by.as_deref()),
        (TaskStatus::Cancelled, Some("system:background_undeclared"))
    );
    let g = get(gone.id).await;
    assert_eq!(
        (g.status, g.cancelled_by.as_deref()),
        (TaskStatus::Cancelled, Some("system:tool_removed"))
    );
    // Audited in the same statement, NULL principal, via tool:<name>.
    let via: Option<String> =
        sqlx::query_scalar("SELECT via FROM authz_audit WHERE resource = $1 AND principal IS NULL")
            .bind(format!("task:{}", g.id.0))
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(via.as_deref(), Some("tool:deleted_tool"));
    // Idempotent: a second pass finds nothing.
    assert_eq!(task::cancel_removed_tools(&w.pool, 100).await.unwrap(), 0);
    // The limit is honoured.
    for t in ["gone_a", "gone_b", "gone_c"] {
        job_row(&w, t).await;
    }
    assert_eq!(task::cancel_removed_tools(&w.pool, 2).await.unwrap(), 2);
    assert_eq!(task::cancel_removed_tools(&w.pool, 2).await.unwrap(), 1);
}

#[tokio::test]
async fn cancel_disabled_principal_jobs_cancels_only_running_job_rows_of_disabled_users() {
    let w = world().await;
    let bob = PrincipalId(insert_user(&w.pool, "bob", None, "active").await);
    let alice_job = job_row(&w, "slow").await; // alice stays active: positive control
    let CreateOutcome::Created(bob_job) = job(&w, bob, "slow", 1000).await else {
        panic!("bob's job not created")
    };
    let CreateOutcome::Created(bob_job2) = job(&w, bob, "other", 1000).await else {
        panic!("bob's second job not created")
    };
    let bob_cap = {
        let mut n = nt(&w, "echo", "bob-cap");
        n.principal = bob;
        match task::create_task(&w.pool, &n).await.unwrap() {
            CreateOutcome::Created(r) => r,
            other => panic!("{other:?}"),
        }
    };
    // Nothing disabled yet: nothing happens.
    assert_eq!(
        task::cancel_disabled_principal_jobs(&w.pool, 100)
            .await
            .unwrap(),
        0
    );
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(bob.0)
        .execute(&w.pool)
        .await
        .unwrap();
    // The limit is honoured.
    assert_eq!(
        task::cancel_disabled_principal_jobs(&w.pool, 1)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        task::cancel_disabled_principal_jobs(&w.pool, 100)
            .await
            .unwrap(),
        1
    );
    let get = |id: TaskId| {
        let pool = w.pool.clone();
        async move { task::get_task(&pool, id).await.unwrap().unwrap() }
    };
    for id in [bob_job.id, bob_job2.id] {
        let r = get(id).await;
        assert_eq!(
            (
                r.status,
                r.cancelled_by.as_deref(),
                r.cancel_reason.as_deref()
            ),
            (
                TaskStatus::Cancelled,
                Some("system:principal_disabled"),
                Some("principal_disabled")
            )
        );
    }
    assert_eq!(get(alice_job.id).await.status, TaskStatus::Running);
    assert_eq!(
        get(bob_cap.id).await.status,
        TaskStatus::Running,
        "capability rows are never touched here"
    );
    let via: Option<String> =
        sqlx::query_scalar("SELECT via FROM authz_audit WHERE resource = $1 AND principal IS NULL")
            .bind(format!("task:{}", bob_job.id.0))
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(via.as_deref(), Some("tool:slow"));
    // Idempotent.
    assert_eq!(
        task::cancel_disabled_principal_jobs(&w.pool, 100)
            .await
            .unwrap(),
        0
    );
}

// ---- task progress note (docs/specs/2026-10-24-v2-tool-grants-and-task-progress.md 4.6) ----

/// Pretend the last progress write happened `secs` ago (the test moves the clock COLUMN; nothing sleeps).
async fn age_progress(pool: &PgPool, id: TaskId, secs: i64) {
    sqlx::query("UPDATE task SET progress_at = now() - $2::bigint * interval '1 second' WHERE id = $1")
        .bind(id.0)
        .bind(secs)
        .execute(pool)
        .await
        .unwrap();
}

async fn progress(w: &World, cap: &str, ext: &str, note: &str) -> task::ProgressOutcome {
    task::record_progress(&w.pool, "capability", cap, ext, note).await.unwrap()
}

fn recorded(o: task::ProgressOutcome) -> task::TaskRow {
    match o {
        task::ProgressOutcome::Recorded(r) => r,
        other => panic!("expected Recorded, got {other:?}"),
    }
}

#[tokio::test]
async fn record_progress_writes_note_and_time_on_a_running_capability_task() {
    let w = world().await;
    let row = created(&w, "echo", "scan-1").await;
    assert!(row.progress_note.is_none() && row.progress_at.is_none() && row.origin_tool.is_none());
    let r = recorded(progress(&w, "echo", "scan-1", "indexing 3 of 12").await);
    assert_eq!(r.progress_note.as_deref(), Some("indexing 3 of 12"));
    assert!(r.progress_at.is_some());
    assert_eq!(r.status, TaskStatus::Running, "a progress write never changes the status");
}

#[tokio::test]
async fn record_progress_is_latest_wins() {
    let w = world().await;
    let row = created(&w, "echo", "scan-1").await;
    recorded(progress(&w, "echo", "scan-1", "first").await);
    age_progress(&w.pool, row.id, 11).await;
    let r = recorded(progress(&w, "echo", "scan-1", "second").await);
    assert_eq!(r.progress_note.as_deref(), Some("second"));
}

#[tokio::test]
async fn record_progress_twice_inside_ten_seconds_is_rate_limited_with_retry_after() {
    // Mutation that must make this fail: remove the `progress_at <= now() - interval` predicate from the UPDATE.
    let w = world().await;
    let row = created(&w, "echo", "scan-1").await;
    recorded(progress(&w, "echo", "scan-1", "first").await);
    match progress(&w, "echo", "scan-1", "second").await {
        task::ProgressOutcome::RateLimited { retry_after_secs } => {
            assert!((1..=10).contains(&retry_after_secs), "{retry_after_secs}")
        }
        other => panic!("expected RateLimited, got {other:?}"),
    }
    let now = task::get_task(&w.pool, row.id).await.unwrap().unwrap();
    assert_eq!(now.progress_note.as_deref(), Some("first"), "the first note stands");
}

#[tokio::test]
async fn record_progress_on_completed_cancelled_and_timed_out_tasks_is_not_running_and_writes_nothing() {
    let w = world().await;
    let done = created(&w, "echo", "done").await;
    task::complete_task(&w.pool, "capability", "echo", "done", &json!([]), false, task::ResultFiltered::None).await.unwrap();
    let cancelled = created(&w, "echo", "cancelled").await;
    end_job(&w.pool, cancelled.id).await; // generic: marks any row cancelled
    let late = created(&w, "echo", "late").await;
    sqlx::query("UPDATE task SET deadline_at = now() - interval '1 second' WHERE id = $1")
        .bind(late.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    task::complete_task(&w.pool, "capability", "echo", "late", &json!([]), false, task::ResultFiltered::None).await.unwrap(); // -> timed_out
    for (ext, id) in [("done", done.id), ("cancelled", cancelled.id), ("late", late.id)] {
        assert!(matches!(progress(&w, "echo", ext, "x").await, task::ProgressOutcome::NotRunning), "{ext}");
        let r = task::get_task(&w.pool, id).await.unwrap().unwrap();
        assert!(r.progress_note.is_none() && r.progress_at.is_none(), "{ext}: nothing written");
    }
    // Positive control: a running task takes the note.
    created(&w, "echo", "live").await;
    recorded(progress(&w, "echo", "live", "x").await);
}

#[tokio::test]
async fn record_progress_past_the_deadline_is_not_running_and_does_not_transition_the_row() {
    let w = world().await;
    let row = created(&w, "echo", "scan-1").await;
    sqlx::query("UPDATE task SET deadline_at = now() - interval '1 second' WHERE id = $1")
        .bind(row.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    assert!(matches!(progress(&w, "echo", "scan-1", "x").await, task::ProgressOutcome::NotRunning));
    let r = task::get_task(&w.pool, row.id).await.unwrap().unwrap();
    assert_eq!(r.status, TaskStatus::Running, "G14: the sweeper owns the timed_out transition");
    assert!(r.progress_note.is_none());
}

#[tokio::test]
async fn record_progress_past_the_deadline_with_a_fresh_note_is_not_running_not_rate_limited() {
    let w = world().await;
    let row = created(&w, "echo", "scan-1").await;
    recorded(progress(&w, "echo", "scan-1", "fresh").await);
    sqlx::query("UPDATE task SET deadline_at = now() - interval '1 second' WHERE id = $1")
        .bind(row.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    assert!(matches!(progress(&w, "echo", "scan-1", "x").await, task::ProgressOutcome::NotRunning));
}

#[tokio::test]
async fn record_progress_on_a_job_row_or_another_capabilitys_id_is_not_found() {
    let w = world().await;
    created(&w, "echo", "scan-1").await;
    let j = job_row(&w, "scan").await;
    // A job row, even addressed with its own tool name as the "capability".
    assert!(matches!(progress(&w, "scan", &j.external_id, "x").await, task::ProgressOutcome::NotFound));
    // Another capability's id, and an unknown id.
    assert!(matches!(progress(&w, "other", "scan-1", "x").await, task::ProgressOutcome::NotFound));
    assert!(matches!(progress(&w, "echo", "never", "x").await, task::ProgressOutcome::NotFound));
    // Control: the owner is found.
    recorded(progress(&w, "echo", "scan-1", "x").await);
}

#[tokio::test]
async fn record_progress_finds_a_mixed_case_external_id() {
    let w = world().await;
    let row = created(&w, "echo", "Scan-A1").await;
    recorded(progress(&w, "echo", "Scan-A1", "one").await);
    age_progress(&w.pool, row.id, 11).await;
    recorded(progress(&w, "echo", "scan-a1", "two").await);
}

#[tokio::test]
async fn two_concurrent_progress_updates_one_wins_one_is_rate_limited() {
    let w = world().await;
    created(&w, "echo", "scan-1").await;
    let (a, b) = tokio::join!(
        task::record_progress(&w.pool, "capability", "echo", "scan-1", "a"),
        task::record_progress(&w.pool, "capability", "echo", "scan-1", "b"),
    );
    let outcomes = [a.unwrap(), b.unwrap()];
    let won = outcomes.iter().filter(|o| matches!(o, task::ProgressOutcome::Recorded(_))).count();
    let limited = outcomes.iter().filter(|o| matches!(o, task::ProgressOutcome::RateLimited { .. })).count();
    assert_eq!((won, limited), (1, 1), "{outcomes:?}");
}

#[tokio::test]
async fn the_note_survives_completion() {
    let w = world().await;
    let row = created(&w, "echo", "scan-1").await;
    recorded(progress(&w, "echo", "scan-1", "almost done").await);
    task::complete_task(&w.pool, "capability", "echo", "scan-1", &json!([]), false, task::ResultFiltered::None).await.unwrap();
    let r = task::get_task(&w.pool, row.id).await.unwrap().unwrap();
    assert_eq!(r.status, TaskStatus::Completed);
    assert_eq!(r.progress_note.as_deref(), Some("almost done"));
    assert!(r.progress_at.is_some());
}

#[tokio::test]
async fn create_task_stores_a_safe_origin_tool_and_nulls_an_unsafe_one() {
    let w = world().await;
    let mut safe = nt(&w, "echo", "o-1");
    safe.origin_tool = Some("slow_task");
    let mut unsafe_name = nt(&w, "echo", "o-2");
    unsafe_name.origin_tool = Some("Query");
    let none = nt(&w, "echo", "o-3");
    let origin = |o: CreateOutcome| match o {
        CreateOutcome::Created(r) => r.origin_tool,
        other => panic!("{other:?}"),
    };
    assert_eq!(origin(task::create_task(&w.pool, &safe).await.unwrap()).as_deref(), Some("slow_task"));
    assert_eq!(origin(task::create_task(&w.pool, &unsafe_name).await.unwrap()), None);
    assert_eq!(origin(task::create_task(&w.pool, &none).await.unwrap()), None);
}

#[tokio::test]
async fn migration_0053_adds_progress_columns_and_checks() {
    let w = world().await;
    let row = created(&w, "echo", "scan-1").await;
    let set = |note: Option<String>, at: &'static str| {
        let pool = w.pool.clone();
        async move {
            sqlx::query(&format!("UPDATE task SET progress_note = $2, progress_at = {at} WHERE id = $1"))
                .bind(row.id.0)
                .bind(note)
                .execute(&pool)
                .await
        }
    };
    assert!(set(Some("x".repeat(201)), "now()").await.is_err(), "201 characters");
    assert!(set(Some("a\tb".into()), "now()").await.is_err(), "control character");
    assert!(set(Some("note".into()), "NULL").await.is_err(), "a note needs its time (task_progress_shape)");
    assert!(set(Some("x".repeat(200)), "now()").await.is_ok(), "200 characters");
    assert!(set(None, "now()").await.is_ok(), "erasure nulls the note and keeps the time");
}

/// G19: the Rust rule (`valid_description`) and the migration CHECK accept and reject the same strings.
#[tokio::test]
async fn the_progress_check_and_valid_description_agree() {
    let w = world().await;
    let row = created(&w, "echo", "scan-1").await;
    let table: Vec<String> = vec![
        "ok".into(),
        "a\tb".into(),
        "a\nb".into(),
        "a\u{7f}b".into(),
        "a\u{85}b".into(),
        "a\u{2028}b".into(),
        "a\u{2029}b".into(),
        "emoji 😀".into(),
        "x".repeat(200),
        "x".repeat(201),
        String::new(),
    ];
    for s in table {
        let db_ok = sqlx::query("UPDATE task SET progress_note = $2, progress_at = now() WHERE id = $1")
            .bind(row.id.0)
            .bind(&s)
            .execute(&w.pool)
            .await
            .is_ok();
        assert_eq!(db_ok, task::valid_description(&s), "{s:?}");
    }
}

// ---------- migration 0072 (subagents Task 6): the `agent` task source ----------

async fn agent_with(
    w: &World,
    principal: PrincipalId,
    profile: &str,
    cap: i64,
    refuse: Option<&'static str>,
) -> CreateOutcome {
    let id = uuid::Uuid::new_v4();
    let ext = task::agent_external_id(id);
    task::create_task(
        &w.pool,
        &NewTask {
            scope_from: None,
            budget: None,
            max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
            chain_depth: 0,
            source: "agent",
            id: Some(id),
            global_cap: Some(cap),
            capability: profile,
            external_id: &ext,
            principal,
            channel_instance: &w.channel,
            conversation_ref: "c1",
            conversation_id: w.conv.0,
            origin_turn_id: "turn-1",
            description: "subagent general: look into it",
            deadline_seconds: 3600,
            refuse,
            origin_tool: Some("kubeclaw/start_agent"),
            parent: None,
        },
    )
    .await
    .unwrap()
}

async fn agent_row(w: &World, principal: PrincipalId) -> task::TaskRow {
    match agent_with(w, principal, "general", 1000, None).await {
        CreateOutcome::Created(r) => r,
        other => panic!("{other:?}"),
    }
}

#[test]
fn via_label_and_the_agent_key_helpers_are_the_spec_strings() {
    assert_eq!(task::via_label("agent", "general"), "agent:general");
    assert_eq!(task::via_label("job", "scan"), "tool:scan", "the job arm is unchanged");
    assert_eq!(task::via_label("capability", "scan"), "capability:scan", "so is the capability arm");
    let id = uuid::Uuid::parse_str("0b0f6a52-1111-4222-8333-444455556666").unwrap();
    assert_eq!(task::agent_external_id(id), "agent:0b0f6a52-1111-4222-8333-444455556666");
    assert!(task::valid_external_id(&task::agent_external_id(id)), "an agent key passes the shared id validator");
    assert_eq!(task::AGENT_KEY_PREFIX, "agent:");
}

#[tokio::test]
async fn create_task_agent_arm_counts_only_agent_rows() {
    let w = world().await;
    let bob = user(&w, "bob").await;
    // Two running Jobs: they never count against the agent cap.
    job_row(&w, "slow").await;
    job_row(&w, "slow").await;
    // An agent cap of 2: two are created (across principals: the cap is global), the third is refused and writes nothing.
    let a1 = agent_row_with_cap(&w, w.principal, 2).await;
    agent_row_with_cap(&w, bob, 2).await;
    let rows = count_rows(&w.pool).await;
    assert!(matches!(agent_with(&w, w.principal, "general", 2, None).await, CreateOutcome::CapacityReached));
    assert_eq!(count_rows(&w.pool).await, rows, "CapacityReached writes NO row");
    assert_eq!((a1.source.as_str(), a1.capability.as_str()), ("agent", "general"));
    assert_eq!(a1.external_id, task::agent_external_id(a1.id.0));
    // D11 (docs/specs/2026-11-23-v2-subagent-hardening.md): `create_task` stores the `kubeclaw/start_agent` constant for an agent task even
    // though `rbac::safe_tool_name` refuses it; delivery still authorizes the start tool by its own constant (`delivery_resources`).
    assert_eq!(a1.origin_tool.as_deref(), Some("kubeclaw/start_agent"));

    // The Job cap counts Jobs only: two Jobs run, and two agent rows do not make it three.
    assert!(matches!(job(&w, bob, "slow", 3).await, CreateOutcome::Created(_)));
    assert!(matches!(job(&w, bob, "slow", 3).await, CreateOutcome::CapacityReached), "three Jobs: the Job cap of 3 is reached");
    // An agent cap of 3 admits a third agent: Jobs are not counted against it.
    assert!(matches!(agent_with(&w, w.principal, "general", 3, None).await, CreateOutcome::Created(_)));

    // Only RUNNING rows count: ending one frees a slot at cap 3 (three agents running now).
    assert!(matches!(agent_with(&w, w.principal, "general", 3, None).await, CreateOutcome::CapacityReached));
    end_job(&w.pool, a1.id).await;
    assert!(matches!(agent_with(&w, w.principal, "general", 3, None).await, CreateOutcome::Created(_)), "an ended row frees its slot");

    // A refusal (the task_create quota) is born cancelled and ignores the cap, exactly as for a Job.
    match agent_with(&w, w.principal, "general", 1, Some("quota")).await {
        CreateOutcome::Refused { row, reason } => {
            assert_eq!((reason, row.status), ("quota", TaskStatus::Cancelled));
        }
        other => panic!("{other:?}"),
    }

    // The arm insists on a pre-generated id, the cap, and the `agent:<id>` key.
    let id = uuid::Uuid::new_v4();
    let ext = task::agent_external_id(id);
    let mut n = jnt(&w, w.principal, id, &ext, "general", 10, None);
    n.source = "agent";
    assert!(matches!(task::create_task(&w.pool, &n).await.unwrap(), CreateOutcome::Created(_)), "positive control");
    let other = uuid::Uuid::new_v4();
    let wrong_key = task::agent_external_id(id);
    let mut bad = jnt(&w, w.principal, other, &wrong_key, "general", 10, None);
    bad.source = "agent";
    assert!(task::create_task(&w.pool, &bad).await.is_err(), "an agent key that is not its own id");
    let mut no_id = jnt(&w, w.principal, other, &ext, "general", 10, None);
    no_id.source = "agent";
    no_id.id = None;
    assert!(task::create_task(&w.pool, &no_id).await.is_err(), "no pre-generated id");
    let mut no_cap = jnt(&w, w.principal, other, &ext, "general", 10, None);
    no_cap.source = "agent";
    no_cap.global_cap = None;
    assert!(task::create_task(&w.pool, &no_cap).await.is_err(), "no global cap");
}

async fn agent_row_with_cap(w: &World, principal: PrincipalId, cap: i64) -> task::TaskRow {
    match agent_with(w, principal, "general", cap, None).await {
        CreateOutcome::Created(r) => r,
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn conversation_delete_audits_agent_via() {
    let w = world().await;
    let agent = agent_row(&w, w.principal).await;
    let tool_job = job_row(&w, "slow").await;
    let cap = created(&w, "echo", "scan-1").await;
    sqlx::query("DELETE FROM conversation WHERE id = $1").bind(w.conv.0).execute(&w.pool).await.unwrap();
    for (row, via) in [(&agent, "agent:general"), (&tool_job, "tool:slow"), (&cap, "capability:echo")] {
        let r = task::get_task(&w.pool, row.id).await.unwrap().unwrap();
        assert_eq!((r.status, r.cancelled_by.as_deref()), (TaskStatus::Cancelled, Some("system:conversation_deleted")));
        let audited: Option<String> = sqlx::query_scalar(
            "SELECT via FROM authz_audit WHERE resource = $1 AND principal IS NULL AND reason = 'task cancelled by system: conversation_deleted'",
        )
        .bind(format!("task:{}", row.id.0))
        .fetch_one(&w.pool)
        .await
        .unwrap();
        assert_eq!(audited.as_deref(), Some(via), "the via follows the row's source");
    }
}

#[tokio::test]
async fn agent_rows_follow_the_timeout_and_disabled_principal_sweeps_with_their_own_via() {
    let w = world().await;
    let bob = user(&w, "bob").await;
    let timed = agent_row(&w, w.principal).await;
    let bobs = agent_row(&w, bob).await;
    let bobs_cap = {
        let mut n = nt(&w, "echo", "bob-cap");
        n.principal = bob;
        match task::create_task(&w.pool, &n).await.unwrap() {
            CreateOutcome::Created(r) => r,
            other => panic!("{other:?}"),
        }
    };
    sqlx::query("UPDATE task SET deadline_at = now() - interval '1 second' WHERE id = $1").bind(timed.id.0).execute(&w.pool).await.unwrap();
    assert_eq!(task::timeout_overdue(&w.pool, 10).await.unwrap(), vec![timed.id]);
    let via = |id: TaskId, like: &'static str| {
        let pool = w.pool.clone();
        async move {
            sqlx::query_scalar::<_, Option<String>>("SELECT via FROM authz_audit WHERE resource = $1 AND reason LIKE $2")
                .bind(format!("task:{}", id.0))
                .bind(like)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    assert_eq!(via(timed.id, "task timed out%").await.as_deref(), Some("agent:general"));

    // A disabled principal's agent row is cancelled and audited under its agent via; a capability row of theirs is not touched.
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#).bind(bob.0).execute(&w.pool).await.unwrap();
    assert_eq!(task::cancel_disabled_principal_jobs(&w.pool, 10).await.unwrap(), 1);
    let r = task::get_task(&w.pool, bobs.id).await.unwrap().unwrap();
    assert_eq!((r.status, r.cancelled_by.as_deref()), (TaskStatus::Cancelled, Some("system:principal_disabled")));
    assert_eq!(via(bobs.id, "task cancelled by system%").await.as_deref(), Some("agent:general"));
    assert_eq!(task::get_task(&w.pool, bobs_cap.id).await.unwrap().unwrap().status, TaskStatus::Running);
}

#[tokio::test]
async fn the_table_enforces_the_agent_key_space() {
    let w = world().await;
    let raw = |source: &'static str, id: uuid::Uuid, ext: String| {
        let (pool, user, conv) = (w.pool.clone(), w.principal.0, w.conv.0);
        async move {
            sqlx::query(
                "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, conversation_ref, \
                    conversation_id, origin_turn_id, description, deadline_at) \
                 VALUES ($1, $2, 'general', $3, lower($3), $4, 'chan-1', 'c1', $5, 't', 'd', now() + interval '1 hour')",
            )
            .bind(id)
            .bind(source)
            .bind(ext)
            .bind(user)
            .bind(conv)
            .execute(&pool)
            .await
        }
    };
    let id = uuid::Uuid::new_v4();
    assert!(raw("agent", id, format!("agent:{id}")).await.is_ok(), "positive control: the right key");
    let other = uuid::Uuid::new_v4();
    for bad in ["scan-1".to_string(), format!("agent:{id}"), "agent:".to_string(), format!("AGENT:{other}x"), format!("job:{other}")] {
        assert!(raw("agent", other, bad.clone()).await.is_err(), "agent external_id {bad:?} must be refused by task_agent_key_shape");
    }
    // A NEW capability row may not use either reserved prefix, in any case; near misses stay legal.
    for bad in ["agent:x", "AGENT:x", "Agent:abc", "job:x"] {
        assert!(raw("capability", uuid::Uuid::new_v4(), bad.to_string()).await.is_err(), "{bad}");
    }
    for ok in ["agents:x", "agent-1", "xagent:1", "ag:ent"] {
        assert!(raw("capability", uuid::Uuid::new_v4(), ok.to_string()).await.is_ok(), "{ok}");
    }
    // The other sources' lookups never see an agent row.
    let row = agent_row(&w, w.principal).await;
    for src in ["capability", "job"] {
        assert!(task::find_by_external_id(&w.pool, src, "general", &row.external_id).await.unwrap().is_none(), "{src}");
    }
    assert!(task::find_by_external_id(&w.pool, "agent", "general", &row.external_id).await.unwrap().is_some());
}

#[tokio::test]
async fn cancel_task_system_ends_one_running_task_once() {
    let w = world().await;
    let row = agent_row(&w, w.principal).await;
    assert!(task::cancel_task_system(&w.pool, row.id, "agent_start_failed").await.unwrap());
    let r = task::get_task(&w.pool, row.id).await.unwrap().unwrap();
    assert_eq!((r.status, r.cancelled_by.as_deref(), r.cancel_reason.as_deref()), (TaskStatus::Cancelled, Some("system:agent_start_failed"), Some("agent_start_failed")));
    assert!(!task::cancel_task_system(&w.pool, row.id, "agent_start_failed").await.unwrap(), "a task that is not running is left alone");
}

async fn db_depth(w: &World, table: &str, id: uuid::Uuid) -> i32 {
    sqlx::query_scalar(&format!("SELECT chain_depth FROM {table} WHERE id = $1")).bind(id).fetch_one(&w.pool).await.unwrap()
}

/// Migration 0073 (docs/specs/2026-11-23-v2-subagent-hardening.md D1): both tables carry `chain_depth`, default 0, never negative.
#[tokio::test]
async fn task_and_run_chain_depth_default_0() {
    let w = world().await;
    let a = created(&w, "scanner", "ext-depth-a").await;
    assert_eq!(db_depth(&w, "task", a.id.0).await, 0, "a created task stores depth 0");
    let mut n = nt(&w, "scanner", "ext-depth-b");
    n.chain_depth = 3;
    let b = match task::create_task(&w.pool, &n).await.unwrap() {
        CreateOutcome::Created(r) => r,
        o => panic!("{o:?}"),
    };
    assert_eq!(db_depth(&w, "task", b.id.0).await, 3, "a given depth is stored");
    // The column default (a raw insert that names no depth) is 0 on both tables.
    let id = uuid::Uuid::new_v4();
    sqlx::query(
        "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, conversation_ref, \
            conversation_id, origin_turn_id, description, status, deadline_at) \
         VALUES ($1, 'agent', 'general', $2, $2, $3, $4, 'c1', $5, 't1', 'd', 'running', now() + interval '1 hour')",
    )
    .bind(id)
    .bind(format!("agent:{id}"))
    .bind(w.principal.0)
    .bind(&w.channel)
    .bind(w.conv.0)
    .execute(&w.pool)
    .await
    .unwrap();
    assert_eq!(db_depth(&w, "task", id).await, 0, "column default");
    let run = kubeclaw_store::agent_run::insert(
        &w.pool,
        &kubeclaw_store::agent_run::NewRun {
            chain_depth: 2,
            started_by: kubeclaw_store::agent_run::StartedBy::Model,
            started_via: None,
            approval_reachable: false,
            run_depth: 0,
            parent_run_id: None,
            api_key: None,
            attachments: vec![],
            id: None,
            profile: "general".into(),
            mode: "foreground".into(),
            principal: w.principal.0,
            conversation_id: w.conv.0,
            channel_instance_id: w.channel.clone(),
            conversation_ref: "c1".into(),
            parent_turn_id: "t1".into(),
            parent_tool_use_id: "tu".into(),
            task_id: None,
            status: kubeclaw_store::agent_run::RunStatus::Running,
            profile_snapshot: serde_json::json!({}),
            effective_tools: serde_json::json!([]),
            model: None,
            task_text: "x".into(),
        }, uuid::Uuid::from_u128(1), std::time::Duration::from_secs(60), None
    )
    .await
    .unwrap();
    assert_eq!(db_depth(&w, "agent_run", run).await, 2, "NewRun.chain_depth is stored");
    sqlx::query("UPDATE agent_run SET chain_depth = DEFAULT WHERE id = $1").bind(run).execute(&w.pool).await.unwrap();
    assert_eq!(db_depth(&w, "agent_run", run).await, 0, "column default");
}

/// The CHECK refuses a negative depth on both tables (rows exist, so the UPDATE is a real attempt).
#[tokio::test]
async fn negative_chain_depth_is_refused_on_task_and_agent_run() {
    let w = world().await;
    let t = created(&w, "scanner", "ext-neg").await;
    let run = kubeclaw_store::agent_run::insert(
        &w.pool,
        &kubeclaw_store::agent_run::NewRun {
            chain_depth: 0,
            started_by: kubeclaw_store::agent_run::StartedBy::Model,
            started_via: None,
            approval_reachable: false,
            run_depth: 0,
            parent_run_id: None,
            api_key: None,
            attachments: vec![],
            id: None,
            profile: "general".into(),
            mode: "foreground".into(),
            principal: w.principal.0,
            conversation_id: w.conv.0,
            channel_instance_id: w.channel.clone(),
            conversation_ref: "c1".into(),
            parent_turn_id: "t1".into(),
            parent_tool_use_id: "tu".into(),
            task_id: None,
            status: kubeclaw_store::agent_run::RunStatus::Running,
            profile_snapshot: serde_json::json!({}),
            effective_tools: serde_json::json!([]),
            model: None,
            task_text: "x".into(),
        }, uuid::Uuid::from_u128(1), std::time::Duration::from_secs(60), None
    )
    .await
    .unwrap();
    for (table, id) in [("task", t.id.0), ("agent_run", run)] {
        let ok = sqlx::query(&format!("UPDATE {table} SET chain_depth = 1 WHERE id = $1")).bind(id).execute(&w.pool).await;
        assert!(ok.is_ok(), "positive control on {table}");
        let r = sqlx::query(&format!("UPDATE {table} SET chain_depth = -1 WHERE id = $1")).bind(id).execute(&w.pool).await;
        assert!(r.is_err(), "{table}.chain_depth >= 0 is a CHECK");
        assert_eq!(db_depth(&w, table, id).await, 1, "{table}: the refused update changed nothing");
    }
}

/// D11: an agent task stores the `kubeclaw/start_agent` constant; the model-name filter still applies to everything else.
#[tokio::test]
async fn origin_tool_is_stored_for_agent_tasks() {
    let w = world().await;
    let agent = |id: uuid::Uuid, tool: Option<&'static str>, source: &'static str| {
        let external_id: &'static str = Box::leak(format!("agent:{id}").into_boxed_str());
        let mut n = nt(&w, "general", external_id);
        n.source = source;
        n.id = Some(id);
        n.global_cap = Some(10);
        n.origin_tool = tool;
        n
    };
    let id = uuid::Uuid::new_v4();
    let row = match task::create_task(&w.pool, &agent(id, Some("kubeclaw/start_agent"), "agent")).await.unwrap() {
        CreateOutcome::Created(r) => r,
        o => panic!("{o:?}"),
    };
    assert_eq!(row.origin_tool.as_deref(), Some("kubeclaw/start_agent"));
    let stored: Option<String> = sqlx::query_scalar("SELECT origin_tool FROM task WHERE id = $1").bind(id).fetch_one(&w.pool).await.unwrap();
    assert_eq!(stored.as_deref(), Some("kubeclaw/start_agent"));
    // Any other value on an agent task is still filtered (the filter protects model-influenced names).
    let id2 = uuid::Uuid::new_v4();
    let row = match task::create_task(&w.pool, &agent(id2, Some("kubeclaw/evil\ntool"), "agent")).await.unwrap() {
        CreateOutcome::Created(r) => r,
        o => panic!("{o:?}"),
    };
    assert_eq!(row.origin_tool, None, "an unsafe name is dropped");
    // The constant is not special for other sources: a capability task naming it is filtered as before.
    let mut cap = nt(&w, "scanner", "ext-cap-origin");
    cap.origin_tool = Some("kubeclaw/start_agent");
    let row = match task::create_task(&w.pool, &cap).await.unwrap() {
        CreateOutcome::Created(r) => r,
        o => panic!("{o:?}"),
    };
    assert_eq!(row.origin_tool, None, "a capability task still goes through the safe_tool_name filter, which refuses the slash");
}

/// L6 plan note: `complete_task_in_tx` has the semantics of the pool version but never commits; the flag says whether the caller must.
#[tokio::test]
async fn complete_task_in_tx_matches_the_pool_version_and_never_commits() {
    let w = world().await;
    let content = json!([{"type":"text","text":"in tx"}]);

    // Completed: flag true; nothing visible until the caller commits, and a dropped transaction rolls back.
    let a = created(&w, "echo", "tx-a").await;
    let mut tx = w.pool.begin().await.unwrap();
    let (out, commit) = task::complete_task_in_tx(&mut tx, "capability", "echo", "tx-a", &content, false, None, task::ResultFiltered::None).await.unwrap();
    assert!(matches!(out, CompleteOutcome::Completed(_)) && commit);
    assert_eq!(task::get_task(&w.pool, a.id).await.unwrap().unwrap().status, TaskStatus::Running, "not committed yet");
    drop(tx);
    assert_eq!(task::get_task(&w.pool, a.id).await.unwrap().unwrap().status, TaskStatus::Running, "a dropped tx rolls back");
    let mut tx = w.pool.begin().await.unwrap();
    let (_, commit) = task::complete_task_in_tx(&mut tx, "capability", "echo", "tx-a", &content, false, None, task::ResultFiltered::None).await.unwrap();
    assert!(commit);
    tx.commit().await.unwrap();
    let done = task::get_task(&w.pool, a.id).await.unwrap().unwrap();
    assert_eq!((done.status, done.delivery), (TaskStatus::Completed, DeliveryStatus::Pending));
    // The same call again: AlreadyCompleted, nothing to commit.
    let mut tx = w.pool.begin().await.unwrap();
    let (out, commit) = task::complete_task_in_tx(&mut tx, "capability", "echo", "tx-a", &content, false, None, task::ResultFiltered::None).await.unwrap();
    assert!(matches!(out, CompleteOutcome::AlreadyCompleted(_)) && !commit);

    // Deadline passed: NotRunning WITH a write to commit (the timed_out flip), exactly what the pool version commits.
    let d = created(&w, "echo", "tx-d").await;
    sqlx::query("UPDATE task SET deadline_at = now() - interval '1 second' WHERE id = $1").bind(d.id.0).execute(&w.pool).await.unwrap();
    let mut tx = w.pool.begin().await.unwrap();
    let (out, commit) = task::complete_task_in_tx(&mut tx, "capability", "echo", "tx-d", &content, false, None, task::ResultFiltered::None).await.unwrap();
    assert!(matches!(out, CompleteOutcome::NotRunning) && commit);
    assert_eq!(task::get_task(&w.pool, d.id).await.unwrap().unwrap().status, TaskStatus::Running, "the flip is not committed by the function");
    tx.commit().await.unwrap();
    let late = task::get_task(&w.pool, d.id).await.unwrap().unwrap();
    assert_eq!((late.status, late.delivery, late.result_preview), (TaskStatus::TimedOut, DeliveryStatus::Pending, None));

    // Cancelled and unknown: no write.
    let c = created(&w, "echo", "tx-c").await;
    task::cancel_owned_task(&w.pool, w.principal, "chan-1", "c1", TaskId(c.id.0)).await.unwrap();
    let mut tx = w.pool.begin().await.unwrap();
    let (out, commit) = task::complete_task_in_tx(&mut tx, "capability", "echo", "tx-c", &content, false, None, task::ResultFiltered::None).await.unwrap();
    assert!(matches!(out, CompleteOutcome::NotRunning) && !commit);
    let (out, commit) = task::complete_task_in_tx(&mut tx, "capability", "echo", "nope", &content, false, None, task::ResultFiltered::None).await.unwrap();
    assert!(matches!(out, CompleteOutcome::NotFound) && !commit);
}

#[tokio::test]
async fn result_filtered_is_written_with_the_completion() {
    let w = world().await;
    sqlx::query(
        "INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, hook_config, uses) \
         VALUES ('echo', $1, 'http://echo:8080/mcp', '{}'::text[], ARRAY['kubeclaw.on_task_complete'], \
                 '{\"kubeclaw.on_task_complete\": {\"include_result\": true}}'::jsonb, '{\"tasks\": true}'::jsonb)",
    )
    .bind(format!("registry.example/echo@sha256:{}", "0".repeat(64)))
    .execute(&w.pool)
    .await
    .unwrap();
    let old = created(&w, "echo", "old").await;
    assert_eq!(old.result_filtered, ResultFiltered::None, "a row never completed reads none");
    created(&w, "echo", "red").await;
    created(&w, "echo", "plain").await;
    created(&w, "echo", "wh").await;
    let content = json!([{"type": "text", "text": "the [redacted] result"}]);
    let row = match task::complete_task(&w.pool, "capability", "echo", "red", &content, false, ResultFiltered::Redacted)
        .await
        .unwrap()
    {
        CompleteOutcome::Completed(row) => row,
        other => panic!("{other:?}"),
    };
    assert_eq!(row.result_filtered, ResultFiltered::Redacted);
    let fresh = task::get_task(&w.pool, row.id).await.unwrap().unwrap();
    assert_eq!(fresh.result_filtered, ResultFiltered::Redacted);
    assert_eq!(fresh.result_content.as_ref(), Some(&content));
    assert_eq!(fresh.result_preview.as_deref(), Some("the [redacted] result"));
    let raw: String = sqlx::query_scalar("SELECT result_filtered FROM task WHERE id = $1")
        .bind(row.id.0)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(raw, "redacted");
    let event: (String, Option<String>) = sqlx::query_as("SELECT status, result_text FROM task_event_outbox WHERE task_id = $1")
        .bind(row.id.0)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(event, ("completed".to_string(), Some("the [redacted] result".to_string())));
    match task::complete_task(&w.pool, "capability", "echo", "plain", &content, false, ResultFiltered::None).await.unwrap() {
        CompleteOutcome::Completed(row) => assert_eq!(row.result_filtered, ResultFiltered::None),
        other => panic!("{other:?}"),
    }
    match task::complete_task(&w.pool, "capability", "echo", "wh", &content, true, ResultFiltered::Withheld).await.unwrap() {
        CompleteOutcome::Completed(row) => assert_eq!(row.result_filtered, ResultFiltered::Withheld),
        other => panic!("{other:?}"),
    }
    for f in [ResultFiltered::None, ResultFiltered::Redacted, ResultFiltered::Withheld] {
        assert_eq!(ResultFiltered::parse(f.as_str()), Some(f));
    }
    assert_eq!(ResultFiltered::parse("other"), None);
    assert_eq!(ResultFiltered::default(), ResultFiltered::None);
}

#[tokio::test]
async fn tool_of_returns_origin_tool() {
    let w = world().await;
    let mut with = nt(&w, "echo", "t-1");
    with.origin_tool = Some("x");
    assert!(matches!(task::create_task(&w.pool, &with).await.unwrap(), CreateOutcome::Created(_)));
    created(&w, "echo", "t-2").await;
    assert_eq!(task::tool_of(&w.pool, "capability", "echo", "t-1").await.unwrap(), Some(Some("x".to_string())));
    assert_eq!(task::tool_of(&w.pool, "capability", "echo", "t-2").await.unwrap(), Some(None));
    assert_eq!(task::tool_of(&w.pool, "capability", "echo", "nope").await.unwrap(), None);
}

#[tokio::test]
async fn a_due_only_deferral_counts_once_per_due_window_and_never_touches_a_row_that_is_not_due() {
    let w = world().await;
    created(&w, "echo", "due-only").await;
    let row = match task::complete_task(&w.pool, "capability", "echo", "due-only", &json!([]), false, task::ResultFiltered::None)
        .await
        .unwrap()
    {
        CompleteOutcome::Completed(r) => r,
        other => panic!("{other:?}"),
    };
    // Due: it counts one attempt and backs off exactly like `defer_delivery`.
    assert_eq!(task::defer_delivery_if_due(&w.pool, row.id).await.unwrap(), Some(1));
    let deferred = task::get_task(&w.pool, row.id).await.unwrap().unwrap();
    let wait = (deferred.next_attempt_at.unwrap() - Utc::now()).num_seconds();
    assert!((3..=6).contains(&wait), "first backoff is about 5 s, got {wait}");
    // Not due any more (a peer deferred it): no attempt, no new backoff.
    assert_eq!(task::defer_delivery_if_due(&w.pool, row.id).await.unwrap(), None);
    let again = task::get_task(&w.pool, row.id).await.unwrap().unwrap();
    assert_eq!((again.delivery_attempts, again.next_attempt_at), (1, deferred.next_attempt_at));
    // Due again: the second step of the backoff.
    sqlx::query("UPDATE task SET next_attempt_at = now() - interval '1 second' WHERE id = $1")
        .bind(row.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(task::defer_delivery_if_due(&w.pool, row.id).await.unwrap(), Some(2));
    // A row that is no longer pending is never touched.
    assert!(task::mark_undeliverable(&w.pool, row.id, "conversation_gone").await.unwrap());
    sqlx::query("UPDATE task SET next_attempt_at = now() - interval '1 second' WHERE id = $1")
        .bind(row.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(task::defer_delivery_if_due(&w.pool, row.id).await.unwrap(), None);
}

/// A raw INSERT of a running `source = 'agent'` task, optionally the child of `parent`.
async fn insert_agent_task(w: &World, parent: Option<TaskId>) -> TaskId {
    let id = uuid::Uuid::new_v4();
    sqlx::query(
        "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, \
         conversation_ref, conversation_id, origin_turn_id, description, deadline_at, parent_task_id) \
         VALUES ($1, 'agent', 'general', $2, $2, $3, 'chan-1', 'c1', $4, 'turn-1', 'run', now() + interval '1 hour', $5)",
    )
    .bind(id)
    .bind(format!("agent:{id}"))
    .bind(w.principal.0)
    .bind(w.conv.0)
    .bind(parent.map(|p| p.0))
    .execute(&w.pool)
    .await
    .unwrap();
    TaskId(id)
}

/// Gives the running task `id` a target scope rooted at itself (the way the store sets it on the first scoped run).
async fn scope_root_of_self(w: &World, id: TaskId) {
    sqlx::query("UPDATE task SET target_scope = $2, target_scope_root = id WHERE id = $1")
        .bind(id.0)
        .bind(json!({"targets": [{"cidr": "10.20.30.0/24", "ports": [22]}]}))
        .execute(&w.pool)
        .await
        .unwrap();
}

async fn copy_of_root(w: &World, root: TaskId) -> TaskId {
    let id = uuid::Uuid::new_v4();
    sqlx::query(
        "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, \
         conversation_ref, conversation_id, origin_turn_id, description, deadline_at, parent_task_id, target_scope, target_scope_root) \
         SELECT $1, 'agent', 'general', $2, $2, $3, 'chan-1', 'c1', $4, 'turn-1', 'run', now() + interval '1 hour', NULL, target_scope, target_scope_root \
         FROM task WHERE id = $5",
    )
    .bind(id)
    .bind(format!("agent:{id}"))
    .bind(w.principal.0)
    .bind(w.conv.0)
    .bind(root.0)
    .execute(&w.pool)
    .await
    .unwrap();
    TaskId(id)
}

async fn end_with(w: &World, id: TaskId, status: &str) {
    let sql = match status {
        "completed" => "UPDATE task SET status = 'completed', ended_at = now(), result_preview = 'ok', result_is_error = false, delivery_status = 'pending' WHERE id = $1",
        "cancelled" => "UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'test' WHERE id = $1",
        other => panic!("unsupported status {other}"),
    };
    sqlx::query(sql).bind(id.0).execute(&w.pool).await.unwrap();
}

#[tokio::test]
async fn roots_with_running_tasks_names_a_root_while_its_own_row_runs() {
    let w = world().await;
    let root = insert_agent_task(&w, None).await;
    scope_root_of_self(&w, root).await;
    let got = task::roots_with_running_tasks(&w.pool, &[root.0]).await.unwrap();
    assert_eq!(got, [root.0].into_iter().collect());
    end_with(&w, root, "completed").await;
    assert!(task::roots_with_running_tasks(&w.pool, &[root.0]).await.unwrap().is_empty());
}

#[tokio::test]
async fn roots_with_running_tasks_counts_a_running_copy_after_the_root_row_ended() {
    let w = world().await;
    let root = insert_agent_task(&w, None).await;
    scope_root_of_self(&w, root).await;
    let copy = copy_of_root(&w, root).await;
    end_with(&w, root, "completed").await;
    let got = task::roots_with_running_tasks(&w.pool, &[root.0]).await.unwrap();
    assert_eq!(got, [root.0].into_iter().collect(), "a running copy keeps the root");
    end_with(&w, copy, "cancelled").await;
    assert!(task::roots_with_running_tasks(&w.pool, &[root.0]).await.unwrap().is_empty());
}

#[tokio::test]
async fn roots_with_running_tasks_answers_only_for_the_roots_asked_and_ignores_unscoped_and_missing() {
    let w = world().await;
    let (a, b, c) = (insert_agent_task(&w, None).await, insert_agent_task(&w, None).await, insert_agent_task(&w, None).await);
    scope_root_of_self(&w, a).await;
    scope_root_of_self(&w, b).await;
    // `c` runs with no scope at all; `a` is not asked for.
    let missing = uuid::Uuid::new_v4();
    let got = task::roots_with_running_tasks(&w.pool, &[b.0, c.0, missing]).await.unwrap();
    assert_eq!(got, [b.0].into_iter().collect());
    assert!(task::roots_with_running_tasks(&w.pool, &[]).await.unwrap().is_empty());
    // Cancelled and timed-out rows do not count either.
    end_with(&w, b, "cancelled").await;
    assert!(task::roots_with_running_tasks(&w.pool, &[a.0, b.0]).await.unwrap() == [a.0].into_iter().collect());
}

#[tokio::test]
async fn running_scope_of_root_reads_a_running_copy_when_the_root_row_is_gone() {
    let w = world().await;
    let root = insert_agent_task(&w, None).await;
    scope_root_of_self(&w, root).await;
    let want = json!({"targets": [{"cidr": "10.20.30.0/24", "ports": [22]}]});
    assert_eq!(task::running_scope_of_root(&w.pool, root.0).await.unwrap(), Some(want.clone()));
    let copy = copy_of_root(&w, root).await;
    sqlx::query("DELETE FROM task WHERE id = $1").bind(root.0).execute(&w.pool).await.unwrap();
    assert_eq!(task::running_scope_of_root(&w.pool, root.0).await.unwrap(), Some(want));
    end_with(&w, copy, "cancelled").await;
    assert_eq!(task::running_scope_of_root(&w.pool, root.0).await.unwrap(), None);
    assert_eq!(task::running_scope_of_root(&w.pool, uuid::Uuid::new_v4()).await.unwrap(), None);
}

#[tokio::test]
async fn the_per_principal_cap_is_the_parameter() {
    let w = world().await;
    for i in 0..3 {
        let ext = format!("p-{i}");
        let mut n = nt(&w, "echo", &ext);
        n.max_running_per_principal = 3;
        assert!(matches!(task::create_task(&w.pool, &n).await.unwrap(), CreateOutcome::Created(_)));
    }
    let mut fourth = nt(&w, "echo", "p-3");
    fourth.max_running_per_principal = 3;
    match task::create_task(&w.pool, &fourth).await.unwrap() {
        CreateOutcome::Refused { reason, .. } => assert_eq!(reason, "task_limit"),
        other => panic!("the fourth must be refused at limit 3: {other:?}"),
    }
    // A larger limit admits more than the default.
    let w = world().await;
    for i in 0..25 {
        let ext = format!("q-{i}");
        let mut n = nt(&w, "echo", &ext);
        n.max_running_per_principal = 25;
        assert!(matches!(task::create_task(&w.pool, &n).await.unwrap(), CreateOutcome::Created(_)), "task {i}");
    }
    let mut over = nt(&w, "echo", "q-25");
    over.max_running_per_principal = 25;
    assert!(matches!(task::create_task(&w.pool, &over).await.unwrap(), CreateOutcome::Refused { .. }));
}

#[tokio::test]
async fn agent_headroom_uses_the_principal_cap_parameter() {
    let w = world().await;
    for i in 0..3 {
        created(&w, "echo", &format!("h-{i}")).await;
    }
    assert_eq!(task::agent_headroom(&w.pool, w.principal.0, 100, 3).await.unwrap(), task::Headroom::PrincipalCap);
    assert_eq!(task::agent_headroom(&w.pool, w.principal.0, 100, 4).await.unwrap(), task::Headroom::Ok);
}

#[tokio::test]
async fn own_view_reads_status_and_overdue_on_the_database_clock() {
    let w = world().await;
    let a = nt(&w, "echo", "t-a");
    assert!(matches!(
        task::create_task(&w.pool, &a).await.unwrap(),
        CreateOutcome::Created(_)
    ));
    let v = task::own_view(&w.pool, "echo", "T-A").await.unwrap().unwrap();
    assert_eq!(v.external_id, "t-a");
    assert_eq!(v.status, TaskStatus::Running);
    assert!(!v.overdue, "a future deadline is not overdue");
    assert!(v.ended_at.is_none() && v.cancel_reason.is_none() && v.cancelled_by.is_none());
    sqlx::query("UPDATE task SET deadline_at = now() - interval '1 second' WHERE external_key = 't-a'")
        .execute(&w.pool)
        .await
        .unwrap();
    let v = task::own_view(&w.pool, "echo", "t-a").await.unwrap().unwrap();
    assert!(v.overdue && v.status == TaskStatus::Running);
    sqlx::query("UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'admin:u', cancel_reason = 'cancelled' WHERE external_key = 't-a'")
        .execute(&w.pool)
        .await
        .unwrap();
    let v = task::own_view(&w.pool, "echo", "t-a").await.unwrap().unwrap();
    assert!(!v.overdue, "a non-running row is never overdue");
    assert_eq!(v.status, TaskStatus::Cancelled);
    // Another capability's id, an unknown id, and a job row are all None.
    assert!(task::own_view(&w.pool, "other", "t-a").await.unwrap().is_none());
    assert!(task::own_view(&w.pool, "echo", "nope").await.unwrap().is_none());
    sqlx::query("UPDATE task SET source = 'job', external_id = 'job:' || id::text, external_key = 'job:' || id::text WHERE external_key = 't-a'")
        .execute(&w.pool)
        .await
        .unwrap();
    assert!(task::own_view(&w.pool, "echo", "t-a").await.unwrap().is_none());
}

#[tokio::test]
async fn extend_deadline_outcomes() {
    use kubeclaw_store::task::ExtendOutcome;
    let w = world().await;
    let row = created(&w, "echo", "x-1").await;
    // Extended: the row comes back with created_at + n.
    match task::extend_deadline(&w.pool, row.id, 7200).await.unwrap() {
        ExtendOutcome::Extended(r) => {
            assert_eq!(r.deadline_at, row.created_at + chrono::Duration::seconds(7200));
            assert_eq!(r.status, TaskStatus::Running);
        }
        other => panic!("{other:?}"),
    }
    // Equal is a no-op that still answers Extended; smaller is Earlier (the task is live).
    assert!(matches!(
        task::extend_deadline(&w.pool, row.id, 7200).await.unwrap(),
        ExtendOutcome::Extended(_)
    ));
    assert!(matches!(
        task::extend_deadline(&w.pool, row.id, 7199).await.unwrap(),
        ExtendOutcome::Earlier
    ));
    // Not live: completed, cancelled, timed out, overdue.
    for state in ["completed", "cancelled", "timed_out", "overdue"] {
        let r = created(&w, "echo", &format!("nl-{state}")).await;
        match state {
            "completed" => {
                task::complete_task(
                    &w.pool,
                    "capability",
                    "echo",
                    &r.external_id,
                    &json!([{"type": "text", "text": "x"}]),
                    false,
                    ResultFiltered::None,
                )
                .await
                .unwrap();
            }
            "cancelled" => {
                task::admin_cancel_task(&w.pool, r.id, w.principal).await.unwrap();
            }
            _ => {
                sqlx::query("UPDATE task SET deadline_at = now() - interval '1 second' WHERE id = $1")
                    .bind(r.id.0)
                    .execute(&w.pool)
                    .await
                    .unwrap();
                if state == "timed_out" {
                    assert!(task::timeout_overdue(&w.pool, 100).await.unwrap().contains(&r.id));
                }
            }
        }
        let before = task::get_task(&w.pool, r.id).await.unwrap().unwrap().deadline_at;
        assert!(
            matches!(task::extend_deadline(&w.pool, r.id, 7200).await.unwrap(), ExtendOutcome::NotLive),
            "{state}"
        );
        assert_eq!(task::get_task(&w.pool, r.id).await.unwrap().unwrap().deadline_at, before);
    }
    // Only capability rows are touched: an agent row and a job row of the same shape are NotLive.
    for (i, source) in ["agent", "job"].iter().enumerate() {
        let r = created(&w, "echo", &format!("src-{i}")).await;
        sqlx::query("UPDATE task SET source = $2, external_id = $2 || ':' || id::text, external_key = $2 || ':' || id::text WHERE id = $1")
            .bind(r.id.0)
            .bind(*source)
            .execute(&w.pool)
            .await
            .unwrap();
        let before = task::get_task(&w.pool, r.id).await.unwrap().unwrap().deadline_at;
        assert!(
            matches!(task::extend_deadline(&w.pool, r.id, 7200).await.unwrap(), ExtendOutcome::NotLive),
            "{source}"
        );
        assert_eq!(task::get_task(&w.pool, r.id).await.unwrap().unwrap().deadline_at, before);
    }
    // An unknown id is NotLive.
    assert!(matches!(
        task::extend_deadline(&w.pool, TaskId(uuid::Uuid::new_v4()), 7200).await.unwrap(),
        ExtendOutcome::NotLive
    ));
}

#[tokio::test]
async fn an_extension_after_the_task_ended_is_not_live_never_extended() {
    use kubeclaw_store::task::ExtendOutcome;
    let w = world().await;
    let row = created(&w, "echo", "race-1").await;
    task::complete_task(
        &w.pool,
        "capability",
        "echo",
        "race-1",
        &json!([{"type": "text", "text": "x"}]),
        false,
        ResultFiltered::None,
    )
    .await
    .unwrap();
    assert!(matches!(
        task::extend_deadline(&w.pool, row.id, 7200).await.unwrap(),
        ExtendOutcome::NotLive
    ));
    let after = task::get_task(&w.pool, row.id).await.unwrap().unwrap();
    assert_eq!((after.status, after.deadline_at), (TaskStatus::Completed, row.deadline_at));
}

#[tokio::test]
async fn nested_cap_member_reads_only_capability_rows() {
    let w = world().await;
    for (name, uses) in [("rag", json!({"llm": true, "nested_calls_per_task": 7})), ("plain", json!({}))] {
        sqlx::query("INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, uses) VALUES ($1, $2, $3, '{}', '{}', $4)")
            .bind(name)
            .bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64)))
            .bind(format!("http://{name}:8080/mcp"))
            .bind(uses)
            .execute(&w.pool)
            .await
            .unwrap();
    }
    let cap_task = created(&w, "rag", "ext-1").await.id;
    let plain_task = created(&w, "plain", "ext-2").await.id;
    let job_id = uuid::Uuid::new_v4();
    let job_ext = task::job_external_id(job_id);
    let mut job = nt(&w, "rag", &job_ext);
    job.source = "job";
    job.id = Some(job_id);
    job.global_cap = Some(1000);
    let job_task = match task::create_task(&w.pool, &job).await.unwrap() {
        CreateOutcome::Created(row) => row.id,
        other => panic!("expected Created, got {other:?}"),
    };
    assert_eq!(task::nested_cap_member(&w.pool, cap_task).await.unwrap(), Some(7));
    assert_eq!(task::nested_cap_member(&w.pool, job_task).await.unwrap(), None, "a job row is never read");
    assert_eq!(task::nested_cap_member(&w.pool, plain_task).await.unwrap(), None, "no member");
    assert_eq!(task::nested_cap_member(&w.pool, TaskId(uuid::Uuid::new_v4())).await.unwrap(), None, "no row");
}

#[tokio::test]
async fn tree_children_are_the_direct_children_oldest_first_and_limited() {
    let w = world().await;
    let root = created(&w, "echo", "root").await;
    let mut ids = Vec::new();
    for age in [30, 20, 10] {
        let id = uuid::Uuid::new_v4();
        sqlx::query(
            "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, \
             conversation_ref, conversation_id, origin_turn_id, description, deadline_at, parent_task_id, created_at) \
             VALUES ($1, 'agent', 'general', $2, $2, $3, 'chan-1', 'c1', $4, 't0', 'child', now() + interval '1 hour', $5, \
             now() - make_interval(secs => $6))",
        )
        .bind(id)
        .bind(format!("agent:{id}"))
        .bind(w.principal.0)
        .bind(w.conv.0)
        .bind(root.id.0)
        .bind(f64::from(age))
        .execute(&w.pool)
        .await
        .unwrap();
        ids.push(id);
    }
    let all = task::tree_children(&w.pool, root.id, 10).await.unwrap();
    assert_eq!(all.iter().map(|c| c.task_id).collect::<Vec<_>>(), ids);
    assert!(all.iter().all(|c| c.run_id.is_none() && c.profile == "general" && c.status == TaskStatus::Running));
    let two = task::tree_children(&w.pool, root.id, 2).await.unwrap();
    assert_eq!(two.len(), 2, "the limit applies");
    assert!(task::tree_children(&w.pool, TaskId(ids[0]), 10).await.unwrap().is_empty());
}

#[tokio::test]
async fn tree_children_list_a_child_task_once_when_it_has_two_runs() {
    let w = world().await;
    let root = created(&w, "echo", "root").await;
    let id = uuid::Uuid::new_v4();
    sqlx::query(
        "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, \
         conversation_ref, conversation_id, origin_turn_id, description, deadline_at, parent_task_id) \
         VALUES ($1, 'agent', 'general', $2, $2, $3, 'chan-1', 'c1', $4, 't0', 'child', now() + interval '1 hour', $5)",
    )
    .bind(id)
    .bind(format!("agent:{id}"))
    .bind(w.principal.0)
    .bind(w.conv.0)
    .bind(root.id.0)
    .execute(&w.pool)
    .await
    .unwrap();
    let mut run_ids = Vec::new();
    for age in [60, 5] {
        let run: uuid::Uuid = sqlx::query_scalar(
            "INSERT INTO agent_run (id, profile, mode, principal, conversation_id, channel_instance_id, conversation_ref, \
             parent_turn_id, parent_tool_use_id, task_id, status, profile_snapshot, effective_tools, task_text, created_at) \
             VALUES (gen_random_uuid(), 'general', 'background', $1, $2, 'chan-1', 'c1', 't0', 'tu', $3, 'pending', '{}', '[]', 'x', \
             now() - make_interval(secs => $4)) RETURNING id",
        )
        .bind(w.principal.0)
        .bind(w.conv.0)
        .bind(id)
        .bind(f64::from(age))
        .fetch_one(&w.pool)
        .await
        .unwrap();
        run_ids.push(run);
    }
    let kids = task::tree_children(&w.pool, root.id, 10).await.unwrap();
    assert_eq!(kids.len(), 1);
    assert_eq!(kids[0].run_id, Some(run_ids[1]), "the newest run is the one shown");
}

#[tokio::test]
async fn running_ids_of_turn_names_only_running_rows_of_that_turn_in_creation_order() {
    let w = world().await;
    insert_channel(&w.pool, "chan-2", "none").await;
    let conv2 = load_or_create_conversation(&w.pool, "chan-1", "c2").await.unwrap();
    let conv_other_chan = load_or_create_conversation(&w.pool, "chan-2", "c1").await.unwrap();
    let a = created(&w, "scanner", "ext-a").await;
    let b = created(&w, "scanner", "ext-b").await;
    let c = created(&w, "scanner", "ext-c").await;
    task::complete_task(&w.pool, "capability", "scanner", "ext-c", &json!([{"type": "text", "text": "done"}]), false, task::ResultFiltered::None)
        .await
        .unwrap();
    let mut other_turn = nt(&w, "scanner", "ext-d");
    other_turn.origin_turn_id = "turn-2";
    task::create_task(&w.pool, &other_turn).await.unwrap();
    let mut other_chan = nt(&w, "scanner", "ext-e");
    other_chan.channel_instance = "chan-2";
    other_chan.conversation_id = conv_other_chan.0;
    task::create_task(&w.pool, &other_chan).await.unwrap();
    let mut other_ref = nt(&w, "scanner", "ext-f");
    other_ref.conversation_ref = "c2";
    other_ref.conversation_id = conv2.0;
    task::create_task(&w.pool, &other_ref).await.unwrap();

    // A child row (a run a capability task started) carries the turn's origin but has a parent: it is not named.
    let child = created(&w, "scanner", "ext-g").await.id;
    sqlx::query("UPDATE task SET parent_task_id = $1, source = 'agent', external_id = 'agent:' || id::text, external_key = 'agent:' || id::text WHERE id = $2")
        .bind(a.id.0)
        .bind(child.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let ids = task::running_ids_of_turn(&w.pool, "chan-1", "c1", "turn-1").await.unwrap();
    assert_eq!(ids, vec![a.id, b.id]);
    assert!(!ids.contains(&c.id), "an ended row is not named");
    assert!(!ids.contains(&child), "a child task is not named");
}

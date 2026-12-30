//! `task::cancel_by_capability` (docs/specs/2026-12-29-v2-capability-self-cancel.md 4.2): a capability ends its own task.
use kubeclaw_store::conversation::{load_or_create_conversation, ConversationId};
use kubeclaw_store::task::{
    self, CancelTaskOutcome, CapabilityCancelOutcome, CompleteOutcome, CreateOutcome,
    DeliveryStatus, InjectOutcome, NewTask, ResultFiltered, TaskId, TaskRow, TaskStatus,
};
use kubeclaw_store::PrincipalId;
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

struct World {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    principal: PrincipalId,
    conv: ConversationId,
}

async fn world() -> World {
    let (pool, g) = kubeclaw_test_support::fresh_db_with(
        sqlx::postgres::PgPoolOptions::new().max_connections(8),
    )
    .await;
    let principal = PrincipalId(insert_user(&pool, "alice", None, "active").await);
    insert_channel(&pool, "chan-1", "none").await;
    let conv = load_or_create_conversation(&pool, "chan-1", "c1")
        .await
        .unwrap();
    World {
        pool,
        _g: g,
        principal,
        conv,
    }
}

async fn created(w: &World, capability: &str, source: &str, external_id: &str) -> TaskRow {
    let nt = NewTask {
        scope_from: None,
        budget: None,
        max_running_per_principal: task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
        chain_depth: 0,
        source,
        id: None,
        global_cap: None,
        capability,
        external_id,
        principal: w.principal,
        channel_instance: "chan-1",
        conversation_ref: "c1",
        conversation_id: w.conv.0,
        origin_turn_id: "turn-1",
        description: "scan example.org",
        deadline_seconds: 3600,
        refuse: None,
        origin_tool: None,
        parent: None,
    };
    match task::create_task(&w.pool, &nt).await.unwrap() {
        CreateOutcome::Created(r) => r,
        other => panic!("expected Created, got {other:?}"),
    }
}

async fn cap(w: &World, ext: &str) -> TaskRow {
    created(w, "echo", "capability", ext).await
}

async fn reload(w: &World, id: TaskId) -> TaskRow {
    task::get_task(&w.pool, id).await.unwrap().unwrap()
}

async fn audit_rows(w: &World, id: TaskId) -> Vec<(Option<Uuid>, String, String, String, String)> {
    sqlx::query_as(
        "SELECT principal, verb, verdict, reason, via FROM authz_audit WHERE resource = $1 ORDER BY id",
    )
    .bind(format!("task:{}", id.0))
    .fetch_all(&w.pool)
    .await
    .unwrap()
}

async fn count(w: &World, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(&w.pool).await.unwrap()
}

fn cancelled(o: CapabilityCancelOutcome) -> TaskRow {
    match o {
        CapabilityCancelOutcome::Cancelled(r) => r,
        other => panic!("expected Cancelled, got {other:?}"),
    }
}

#[tokio::test]
async fn cancel_by_capability_stores_the_reason_outcome() {
    let w = world().await;
    for (ext, outcome) in [
        ("f-1", ResultFiltered::Redacted),
        ("f-2", ResultFiltered::Withheld),
        ("f-3", ResultFiltered::None),
    ] {
        let row = cap(&w, ext).await;
        let got = cancelled(
            task::cancel_by_capability(&w.pool, "echo", ext, Some("why"), outcome)
                .await
                .unwrap(),
        );
        assert_eq!(got.result_filtered, outcome);
        assert_eq!(reload(&w, row.id).await.result_filtered, outcome);
    }
}

#[tokio::test]
async fn cancel_by_capability_writes_every_column_audit_and_closes_the_notice() {
    let w = world().await;
    // the cancelling capability declares the task-complete hook: it is told of its own cancel like any other recipient
    sqlx::query(
        "INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks) \
         VALUES ('echo', 'registry.example/echo@sha256:' || repeat('0', 64), 'http://echo:8080/mcp', '{}'::text[], \
                 ARRAY['kubeclaw.on_task_complete'])",
    )
    .execute(&w.pool)
    .await
    .unwrap();
    let row = cap(&w, "t-1").await;
    let got = cancelled(
        task::cancel_by_capability(
            &w.pool,
            "echo",
            "T-1",
            Some("the plan changed"),
            task::ResultFiltered::None,
        )
        .await
        .unwrap(),
    );
    assert_eq!(got.id, row.id);
    for r in [got.clone(), reload(&w, row.id).await] {
        assert_eq!(r.status, TaskStatus::Cancelled);
        assert_eq!(r.cancel_reason.as_deref(), Some("cancelled"));
        assert_eq!(r.cancelled_by.as_deref(), Some("capability-self:echo"));
        assert_eq!(r.cancel_note.as_deref(), Some("the plan changed"));
        assert_eq!(r.delivery, DeliveryStatus::Pending);
        assert!(r.ended_at.is_some() && r.next_attempt_at.is_some() && r.cap_notified_at.is_some());
        assert!(r.result_content.is_none() && r.result_preview.is_none());
        assert_eq!(r.delivery_attempts, 0);
    }
    assert_eq!(
        audit_rows(&w, row.id).await,
        vec![(
            Some(w.principal.0),
            "invoke".to_string(),
            "allow".to_string(),
            "task cancelled by capability".to_string(),
            "capability:echo".to_string()
        )]
    );
    assert!(task::pending_capability_notices(&w.pool, 10)
        .await
        .unwrap()
        .is_empty());
    let events: Vec<(Uuid, String, String, bool)> = sqlx::query_as(
        "SELECT o.task_id, o.capability, o.status, o.occurred_at = t.ended_at \
         FROM task_event_outbox o JOIN task t ON t.id = o.task_id",
    )
    .fetch_all(&w.pool)
    .await
    .unwrap();
    assert_eq!(
        events,
        vec![(row.id.0, "echo".to_string(), "cancelled".to_string(), true)],
        "one event row, written in the cancelling transaction"
    );
    // without a reason the note is NULL
    cap(&w, "t-2").await;
    let r = cancelled(
        task::cancel_by_capability(&w.pool, "echo", "t-2", None, task::ResultFiltered::None)
            .await
            .unwrap(),
    );
    assert_eq!(r.cancel_note, None);
    assert_eq!(r.delivery, DeliveryStatus::Pending);
}

#[tokio::test]
async fn a_second_cancel_is_not_running_and_changes_nothing() {
    let w = world().await;
    let row = cap(&w, "t-1").await;
    cancelled(
        task::cancel_by_capability(
            &w.pool,
            "echo",
            "t-1",
            Some("first"),
            task::ResultFiltered::None,
        )
        .await
        .unwrap(),
    );
    let before = reload(&w, row.id).await;
    let o = task::cancel_by_capability(
        &w.pool,
        "echo",
        "t-1",
        Some("second"),
        task::ResultFiltered::None,
    )
    .await
    .unwrap();
    assert!(matches!(o, CapabilityCancelOutcome::NotRunning), "{o:?}");
    let after = reload(&w, row.id).await;
    assert_eq!(
        (before.cancel_note, before.ended_at, before.next_attempt_at),
        (after.cancel_note, after.ended_at, after.next_attempt_at)
    );
    assert_eq!(audit_rows(&w, row.id).await.len(), 1);
    // an ended task of any other kind is NotRunning too
    cap(&w, "t-3").await;
    task::complete_task(
        &w.pool,
        "capability",
        "echo",
        "t-3",
        &json!([]),
        false,
        ResultFiltered::None,
    )
    .await
    .unwrap();
    let o = task::cancel_by_capability(&w.pool, "echo", "t-3", None, task::ResultFiltered::None)
        .await
        .unwrap();
    assert!(matches!(o, CapabilityCancelOutcome::NotRunning), "{o:?}");
    let done = task::find_by_external_id(&w.pool, "capability", "echo", "t-3")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(done.status, TaskStatus::Completed);
}

#[tokio::test]
async fn foreign_job_agent_unknown_and_erased_rows_are_not_found() {
    let w = world().await;
    let foreign = cap(&w, "t-1").await;
    let job_id = Uuid::new_v4();
    let job_ext = task::job_external_id(job_id);
    sqlx::query(
        "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, \
         conversation_ref, conversation_id, origin_turn_id, description, deadline_at) \
         VALUES ($1, 'job', 'echo', $2, $2, $3, 'chan-1', 'c1', $4, 'turn-1', 'job', now() + interval '1 hour')",
    )
    .bind(job_id)
    .bind(&job_ext)
    .bind(w.principal.0)
    .bind(w.conv.0)
    .execute(&w.pool)
    .await
    .unwrap();
    let parent = cap(&w, "parent").await;
    let agent_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, \
         conversation_ref, conversation_id, origin_turn_id, description, deadline_at, parent_task_id) \
         VALUES ($1, 'agent', 'echo', $2, $2, $3, 'chan-1', 'c1', $4, 'turn-1', 'child', now() + interval '1 hour', $5)",
    )
    .bind(agent_id)
    .bind(format!("agent:{agent_id}"))
    .bind(w.principal.0)
    .bind(w.conv.0)
    .bind(parent.id.0)
    .execute(&w.pool)
    .await
    .unwrap();
    let erased_by = cap(&w, "erased-1").await;
    sqlx::query("UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'system:principal_erased', cancel_reason = 'cancelled' WHERE id = $1")
        .bind(erased_by.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let erased_ref = cap(&w, "erased-2").await;
    sqlx::query("UPDATE task SET conversation_ref = 'erased:principal' WHERE id = $1")
        .bind(erased_ref.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let snapshot = |w: &World| {
        let pool = w.pool.clone();
        async move {
            sqlx::query_as::<_, (String, String, String, bool)>(
                "SELECT external_id, status, delivery_status, cancel_note IS NULL FROM task ORDER BY external_id",
            )
            .fetch_all(&pool)
            .await
            .unwrap()
        }
    };
    let before = snapshot(&w).await;
    let audit_before = count(&w, "SELECT count(*) FROM authz_audit").await;
    for (cap_name, id) in [
        ("other", "t-1"),
        ("echo", job_ext.as_str()),
        ("echo", &format!("agent:{agent_id}")),
        ("echo", "no-such-task"),
        ("echo", "erased-1"),
        ("echo", "erased-2"),
        ("echo", "self"),
    ] {
        let o = task::cancel_by_capability(
            &w.pool,
            cap_name,
            id,
            Some("x"),
            task::ResultFiltered::None,
        )
        .await
        .unwrap();
        assert!(
            matches!(o, CapabilityCancelOutcome::NotFound),
            "{cap_name}/{id}: {o:?}"
        );
    }
    assert_eq!(snapshot(&w).await, before);
    assert_eq!(
        count(&w, "SELECT count(*) FROM authz_audit").await,
        audit_before
    );
    assert_eq!(reload(&w, foreign.id).await.status, TaskStatus::Running);
}

#[tokio::test]
async fn an_overdue_row_is_not_running_and_is_not_written() {
    let w = world().await;
    let row = cap(&w, "t-1").await;
    sqlx::query("UPDATE task SET deadline_at = now() - interval '1 second' WHERE id = $1")
        .bind(row.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let o = task::cancel_by_capability(
        &w.pool,
        "echo",
        "t-1",
        Some("late"),
        task::ResultFiltered::None,
    )
    .await
    .unwrap();
    assert!(matches!(o, CapabilityCancelOutcome::NotRunning), "{o:?}");
    let r = reload(&w, row.id).await;
    assert_eq!(
        (r.status, r.delivery, r.cancel_note),
        (TaskStatus::Running, DeliveryStatus::None, None)
    );
    assert!(audit_rows(&w, row.id).await.is_empty());
}

#[tokio::test]
async fn a_cancel_races_complete_timeout_user_and_admin_cancel_with_one_winner() {
    let w = world().await;
    for i in 0..12 {
        for rival in ["complete", "timeout", "user", "admin", "self"] {
            let ext = format!("r-{rival}-{i}");
            let row = cap(&w, &ext).await;
            if rival == "timeout" {
                // overdue rows are NotRunning for the cancel; race the sweep against a row that becomes overdue under it
                sqlx::query("UPDATE task SET deadline_at = now() + interval '30 milliseconds' WHERE id = $1")
                    .bind(row.id.0)
                    .execute(&w.pool)
                    .await
                    .unwrap();
            }
            let mine = {
                let (pool, ext) = (w.pool.clone(), ext.clone());
                tokio::spawn(async move {
                    task::cancel_by_capability(
                        &pool,
                        "echo",
                        &ext,
                        Some("mine"),
                        task::ResultFiltered::None,
                    )
                    .await
                    .unwrap()
                })
            };
            let theirs = {
                let (pool, ext, principal) = (w.pool.clone(), ext.clone(), w.principal);
                let id = row.id;
                tokio::spawn(async move {
                    match rival {
                        "complete" => {
                            let o = task::complete_task(
                                &pool,
                                "capability",
                                "echo",
                                &ext,
                                &json!([]),
                                false,
                                ResultFiltered::None,
                            )
                            .await
                            .unwrap();
                            matches!(o, CompleteOutcome::Completed(_))
                        }
                        "timeout" => {
                            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
                            task::timeout_overdue(&pool, 10)
                                .await
                                .unwrap()
                                .contains(&id)
                        }
                        "user" => {
                            task::cancel_owned_task(&pool, principal, "chan-1", "c1", id)
                                .await
                                .unwrap()
                                == CancelTaskOutcome::Cancelled
                        }
                        "admin" => {
                            task::admin_cancel_task(&pool, id, principal).await.unwrap()
                                == CancelTaskOutcome::Cancelled
                        }
                        _ => matches!(
                            task::cancel_by_capability(
                                &pool,
                                "echo",
                                &ext,
                                Some("theirs"),
                                task::ResultFiltered::None
                            )
                            .await
                            .unwrap(),
                            CapabilityCancelOutcome::Cancelled(_)
                        ),
                    }
                })
            };
            let (mine, theirs) = (mine.await.unwrap(), theirs.await.unwrap());
            let mine_won = match &mine {
                CapabilityCancelOutcome::Cancelled(_) => true,
                CapabilityCancelOutcome::NotRunning => false,
                CapabilityCancelOutcome::NotFound => panic!("{rival}: NotFound"),
            };
            // timeout: both may lose when the clock passes the deadline first and the sweep runs before the cancel locks
            let r = reload(&w, row.id).await;
            if rival == "timeout" && !mine_won && !theirs {
                assert_eq!(r.status, TaskStatus::Running, "{rival} {i}");
                continue;
            }
            assert!(
                mine_won != theirs,
                "{rival} {i}: mine={mine_won} theirs={theirs} status={:?}",
                r.status
            );
            if mine_won {
                assert_eq!(
                    r.cancelled_by.as_deref(),
                    Some("capability-self:echo"),
                    "{rival} {i}"
                );
                assert_eq!(
                    (r.delivery, r.cancel_note.as_deref()),
                    (DeliveryStatus::Pending, Some("mine"))
                );
                let n = audit_rows(&w, row.id)
                    .await
                    .iter()
                    .filter(|a| a.3 == "task cancelled by capability")
                    .count();
                assert_eq!(n, 1, "{rival} {i}");
            } else {
                // the rival's end state stands: its delivery is what its writer left, never the self-cancel's note
                let want_note = (rival == "self").then_some("theirs");
                assert_eq!(r.cancel_note.as_deref(), want_note, "{rival} {i}");
                assert_eq!(
                    task::is_self_cancelled(r.cancelled_by.as_deref()),
                    rival == "self",
                    "{rival} {i}"
                );
                let n = audit_rows(&w, row.id)
                    .await
                    .iter()
                    .filter(|a| a.3 == "task cancelled by capability")
                    .count();
                assert_eq!(n, usize::from(rival == "self"), "{rival} {i}");
                let want = match rival {
                    "complete" => (TaskStatus::Completed, DeliveryStatus::Pending),
                    "timeout" => (TaskStatus::TimedOut, DeliveryStatus::Pending),
                    "self" => (TaskStatus::Cancelled, DeliveryStatus::Pending),
                    _ => (TaskStatus::Cancelled, DeliveryStatus::None),
                };
                assert_eq!((r.status, r.delivery), want, "{rival} {i}");
            }
        }
    }
}

#[tokio::test]
async fn children_of_the_task_end_parent_ended() {
    let w = world().await;
    let parent = cap(&w, "parent").await;
    let kid_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, \
         conversation_ref, conversation_id, origin_turn_id, description, deadline_at, parent_task_id) \
         VALUES ($1, 'agent', 'general', $2, $2, $3, 'chan-1', 'c1', $4, 'turn-1', 'child', now() + interval '1 hour', $5)",
    )
    .bind(kid_id)
    .bind(format!("agent:{kid_id}"))
    .bind(w.principal.0)
    .bind(w.conv.0)
    .bind(parent.id.0)
    .execute(&w.pool)
    .await
    .unwrap();
    cancelled(
        task::cancel_by_capability(&w.pool, "echo", "parent", None, task::ResultFiltered::None)
            .await
            .unwrap(),
    );
    let kid = reload(&w, TaskId(kid_id)).await;
    assert_eq!(kid.status, TaskStatus::Cancelled);
    assert_eq!(kid.cancelled_by, Some(format!("task:{}", parent.id.0)));
    assert_eq!(kid.cancel_reason.as_deref(), Some("parent_ended"));
    assert_eq!(kid.delivery, DeliveryStatus::None);
}

#[tokio::test]
async fn the_row_is_delivered_by_the_queue_and_never_noticed() {
    let w = world().await;
    let row = cap(&w, "t-1").await;
    cancelled(
        task::cancel_by_capability(
            &w.pool,
            "echo",
            "t-1",
            Some("why"),
            task::ResultFiltered::None,
        )
        .await
        .unwrap(),
    );
    let due = task::pending_deliveries(&w.pool, 10, None).await.unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].id, row.id);
    assert!(due[0].result_content.is_none());
    assert_eq!(due[0].cancel_note.as_deref(), Some("why"));
    assert!(task::lease_delivery(&w.pool, row.id, 60).await.unwrap());
    let asst = json!([{"type":"tool_use","id":"toolu_task_x","name":"kubeclaw/task_result","input":{"task_id": row.id.0}}]);
    let tool = json!([{"type":"tool_result","tool_use_id":"toolu_task_x","content":"framed","is_error":false}]);
    let o = task::inject_result(&w.pool, row.id, w.conv, &asst, &tool, None, None)
        .await
        .unwrap();
    assert!(matches!(o, InjectOutcome::Injected { .. }), "{o:?}");
    let r = reload(&w, row.id).await;
    assert_eq!(r.delivery, DeliveryStatus::Delivered);
    assert_eq!(r.status, TaskStatus::Cancelled);
    assert!(task::pending_capability_notices(&w.pool, 10)
        .await
        .unwrap()
        .is_empty());
    assert!(matches!(
        task::inject_result(&w.pool, row.id, w.conv, &asst, &tool, None, None)
            .await
            .unwrap(),
        InjectOutcome::AlreadyHandled
    ));
}

#[tokio::test]
async fn other_cancel_paths_keep_delivery_none() {
    let w = world().await;
    let a = cap(&w, "a").await;
    let b = cap(&w, "b").await;
    let c = cap(&w, "c").await;
    let d = cap(&w, "d").await;
    let child_parent = cap(&w, "p").await;
    assert_eq!(
        task::cancel_owned_task(&w.pool, w.principal, "chan-1", "c1", a.id)
            .await
            .unwrap(),
        CancelTaskOutcome::Cancelled
    );
    assert_eq!(
        task::admin_cancel_task(&w.pool, b.id, w.principal)
            .await
            .unwrap(),
        CancelTaskOutcome::Cancelled
    );
    assert!(task::cancel_task_system(&w.pool, c.id, "shutdown")
        .await
        .unwrap());
    // a child cancelled through the agent-runs route keeps the caller's `capability:<name>` label
    let kid_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, \
         conversation_ref, conversation_id, origin_turn_id, description, deadline_at, parent_task_id) \
         VALUES ($1, 'agent', 'general', $2, $2, $3, 'chan-1', 'c1', $4, 'turn-1', 'child', now() + interval '1 hour', $5)",
    )
    .bind(kid_id)
    .bind(format!("agent:{kid_id}"))
    .bind(w.principal.0)
    .bind(w.conv.0)
    .bind(child_parent.id.0)
    .execute(&w.pool)
    .await
    .unwrap();
    assert_eq!(
        task::cancel_task_labelled(
            &w.pool,
            TaskId(kid_id),
            w.principal,
            "capability:echo",
            "capability:echo"
        )
        .await
        .unwrap(),
        CancelTaskOutcome::Cancelled
    );
    sqlx::query("DELETE FROM capability_manifest")
        .execute(&w.pool)
        .await
        .unwrap();
    assert!(
        task::cancel_removed_capabilities(&w.pool, 100)
            .await
            .unwrap()
            >= 2
    );
    for id in [a.id, b.id, c.id, TaskId(kid_id), d.id, child_parent.id] {
        let r = reload(&w, id).await;
        assert_eq!(r.status, TaskStatus::Cancelled, "{id:?}");
        assert_eq!(r.delivery, DeliveryStatus::None, "{id:?}");
        assert!(!task::is_self_cancelled(r.cancelled_by.as_deref()));
    }
    assert_eq!(
        count(
            &w,
            "SELECT count(*) FROM task WHERE status = 'cancelled' AND delivery_status <> 'none'"
        )
        .await,
        0
    );
}

#[tokio::test]
async fn the_erase_paths_null_the_note_and_keep_the_check() {
    let w = world().await;
    for (ext, deliver) in [("pending", false), ("delivered", true)] {
        let row = cap(&w, ext).await;
        cancelled(
            task::cancel_by_capability(
                &w.pool,
                "echo",
                ext,
                Some("secret reason"),
                task::ResultFiltered::None,
            )
            .await
            .unwrap(),
        );
        if deliver {
            let asst = json!([{"type":"tool_use","id":"toolu_x","name":"kubeclaw/task_result","input":{"task_id": row.id.0}}]);
            let tool = json!([{"type":"tool_result","tool_use_id":"toolu_x","content":"framed","is_error":false}]);
            task::inject_result(&w.pool, row.id, w.conv, &asst, &tool, None, None)
                .await
                .unwrap();
        }
    }
    let other = insert_user(&w.pool, "bob", None, "active").await;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(w.principal.0)
        .execute(&w.pool)
        .await
        .unwrap();
    // the conversation erase
    kubeclaw_store::conversation::erase(&w.pool, "chan-1", "c1")
        .await
        .unwrap()
        .expect("existed");
    let rows: Vec<(String, Option<String>, String)> = sqlx::query_as(
        "SELECT external_id, cancel_note, delivery_status FROM task ORDER BY external_id",
    )
    .fetch_all(&w.pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        vec![
            ("delivered".to_string(), None, "delivered".to_string()),
            ("pending".to_string(), None, "pending".to_string()),
        ]
    );
    // the principal erase, on a fresh self-cancelled row of the same user
    insert_channel(&w.pool, "chan-2", "none").await;
    let conv2 = load_or_create_conversation(&w.pool, "chan-2", "c2")
        .await
        .unwrap();
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, \
         conversation_ref, conversation_id, origin_turn_id, description, deadline_at, status, ended_at, cancelled_by, \
         cancel_reason, cancel_note, delivery_status, next_attempt_at) \
         VALUES ($1, 'capability', 'echo', 'again', 'again', $2, 'chan-2', 'c2', $3, 'turn-1', 'd', \
                 now() + interval '1 hour', 'cancelled', now(), 'capability-self:echo', 'cancelled', 'why', 'pending', now())",
    )
    .bind(id)
    .bind(w.principal.0)
    .bind(conv2.0)
    .execute(&w.pool)
    .await
    .unwrap();
    kubeclaw_store::principal_erase::erase_principal_rows(
        &w.pool,
        w.principal.0,
        PrincipalId(other),
        "admin",
    )
    .await
    .unwrap();
    let r = reload(&w, TaskId(id)).await;
    assert_eq!(r.cancel_note, None);
    assert_eq!(
        (r.status, r.delivery),
        (TaskStatus::Cancelled, DeliveryStatus::Pending)
    );
    assert_eq!(r.cancelled_by.as_deref(), Some("capability-self:echo"));
}

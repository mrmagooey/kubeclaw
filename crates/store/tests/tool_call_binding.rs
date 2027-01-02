//! The store half of task-bound direct tool calls (docs/specs/2027-01-01-v2-task-bound-tool-calls.md D5, D6): the one start
//! transaction, the scope copy, the subject, the API cap, the "too late" rule, the watch query and the erase of the subject.

use kubeclaw_store::agent_run::{self, BoundTask, NewRun, RunStatus, StartedBy};
use kubeclaw_store::conversation::{self, load_or_create_conversation, ApiConversation};
use kubeclaw_store::principal_erase::erase_principal_rows;
use kubeclaw_store::registry::{self, API_CHANNEL_INSTANCE};
use kubeclaw_store::task::{self, CreateOutcome, NewTask, ParentLink, ScopeStart, TaskId, TaskRow};
use kubeclaw_store::PrincipalId;
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use serde_json::{json, Value};
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

const OWNER: Uuid = Uuid::from_u128(0x6b63_6c65_6173_6500_0000_0000_0000_0135);
const LEASE: Duration = Duration::from_secs(60);

struct World {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    /// The key user (an integration) that starts the calls.
    key: Uuid,
    /// The user whose capability task the calls are bound to.
    subject: Uuid,
    conv: Uuid,
}

async fn world() -> World {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    registry::ensure_api_channel(&pool).await.unwrap();
    insert_channel(&pool, "chan-1", "none").await;
    let key = insert_user(&pool, "integration", None, "active").await;
    let subject = insert_user(&pool, "subject", None, "active").await;
    let conv = load_or_create_conversation(&pool, "chan-1", "c1")
        .await
        .unwrap()
        .0;
    World {
        pool,
        _g: g,
        key,
        subject,
        conv,
    }
}

fn scope() -> Value {
    json!({"targets": [{"host": "h0.example.com", "ports": [443]}]})
}

/// A running capability task of `capability` for `owner` in `w.conv` (optionally of another source via SQL afterwards).
async fn capability_task(
    w: &World,
    owner: Uuid,
    capability: &str,
    ext: &str,
    deadline_seconds: u64,
) -> TaskRow {
    let nt = NewTask {
        chain_depth: 0,
        source: "capability",
        id: None,
        global_cap: None,
        capability,
        external_id: ext,
        principal: PrincipalId(owner),
        channel_instance: "chan-1",
        conversation_ref: "c1",
        conversation_id: w.conv,
        origin_turn_id: "turn-1",
        description: "engagement",
        deadline_seconds,
        refuse: None,
        origin_tool: None,
        parent: None,
        scope_from: None,
        budget: None,
        max_running_per_principal: task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
    };
    match task::create_task(&w.pool, &nt).await.unwrap() {
        CreateOutcome::Created(r) => r,
        other => panic!("expected Created, got {other:?}"),
    }
}

async fn set_scope(w: &World, id: Uuid) {
    sqlx::query("UPDATE task SET target_scope = $2, target_scope_root = id WHERE id = $1")
        .bind(id)
        .bind(scope())
        .execute(&w.pool)
        .await
        .unwrap();
}

fn binding(t: &TaskRow) -> BoundTask {
    BoundTask {
        task: t.id.0,
        subject: t.principal.0,
        capability: t.capability.clone(),
        external_id: t.external_id.clone(),
    }
}

/// A bound start of `run_id` by `w.key` for `bound`, as the coordinator's start makes it: its own API conversation, its own agent task
/// with `scope_from = bound task`, and the pending API run carrying the binding.
async fn bound_start(
    w: &World,
    run_id: Uuid,
    bound: &BoundTask,
    deadline_seconds: u64,
) -> CreateOutcome {
    bound_start_capped(
        w,
        run_id,
        bound,
        deadline_seconds,
        task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
    )
    .await
}

/// [`bound_start`] with the key user's running-task cap set to `cap`.
async fn bound_start_capped(
    w: &World,
    run_id: Uuid,
    bound: &BoundTask,
    deadline_seconds: u64,
    cap: i64,
) -> CreateOutcome {
    let conversation_ref = format!("run:{run_id}");
    let conv = match conversation::create_api_conversation(
        &w.pool,
        API_CHANNEL_INSTANCE,
        &conversation_ref,
        w.key,
    )
    .await
    .unwrap()
    {
        ApiConversation::Created(id) | ApiConversation::Existing(id) => id,
        ApiConversation::PrincipalInactive => panic!("the key user is active"),
    };
    let external_id = task::agent_external_id(run_id);
    let new = NewTask {
        chain_depth: 0,
        source: "agent",
        id: Some(run_id),
        global_cap: Some(100),
        capability: agent_run::TOOL_CALL_PROFILE,
        external_id: &external_id,
        principal: PrincipalId(w.key),
        channel_instance: API_CHANNEL_INSTANCE,
        conversation_ref: &conversation_ref,
        conversation_id: conv,
        origin_turn_id: "api:x",
        description: "direct call",
        deadline_seconds,
        refuse: None,
        origin_tool: Some(task::AGENT_ORIGIN_TOOL),
        parent: None,
        scope_from: Some(bound.task),
        budget: None,
        max_running_per_principal: cap,
    };
    let run = api_run(w.key, run_id, conv, &conversation_ref);
    task::create_bound_task_with_run(&w.pool, &new, &run, OWNER, LEASE, bound)
        .await
        .unwrap()
}

fn api_run(principal: Uuid, id: Uuid, conv: Uuid, conversation_ref: &str) -> NewRun {
    NewRun {
        id: Some(id),
        profile: agent_run::TOOL_CALL_PROFILE.into(),
        mode: "background".into(),
        principal,
        conversation_id: conv,
        channel_instance_id: API_CHANNEL_INSTANCE.into(),
        conversation_ref: conversation_ref.into(),
        parent_turn_id: "api:x".into(),
        parent_tool_use_id: String::new(),
        task_id: Some(id),
        status: RunStatus::Pending,
        profile_snapshot: json!({"name": agent_run::TOOL_CALL_PROFILE}),
        effective_tools: json!(["echo"]),
        model: None,
        task_text: "call".into(),
        chain_depth: 0,
        attachments: vec![],
        started_by: StartedBy::Api,
        started_via: None,
        approval_reachable: false,
        run_depth: 0,
        parent_run_id: None,
        api_key: None,
    }
}

/// An unbound API run of `principal` (its own conversation and task), by the ordinary path.
async fn unbound_run(w: &World, principal: Uuid) -> Uuid {
    let id = Uuid::new_v4();
    let conversation_ref = format!("run:{id}");
    let conv = match conversation::create_api_conversation(
        &w.pool,
        API_CHANNEL_INSTANCE,
        &conversation_ref,
        principal,
    )
    .await
    .unwrap()
    {
        ApiConversation::Created(id) | ApiConversation::Existing(id) => id,
        ApiConversation::PrincipalInactive => panic!("active"),
    };
    let external_id = task::agent_external_id(id);
    let new = NewTask {
        chain_depth: 0,
        source: "agent",
        id: Some(id),
        global_cap: Some(100),
        capability: agent_run::TOOL_CALL_PROFILE,
        external_id: &external_id,
        principal: PrincipalId(principal),
        channel_instance: API_CHANNEL_INSTANCE,
        conversation_ref: &conversation_ref,
        conversation_id: conv,
        origin_turn_id: "api:x",
        description: "direct call",
        deadline_seconds: 600,
        refuse: None,
        origin_tool: Some(task::AGENT_ORIGIN_TOOL),
        parent: None,
        scope_from: None,
        budget: None,
        max_running_per_principal: task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
    };
    assert!(matches!(
        task::create_task(&w.pool, &new).await.unwrap(),
        CreateOutcome::Created(_)
    ));
    agent_run::insert(
        &w.pool,
        &api_run(principal, id, conv, &conversation_ref),
        OWNER,
        LEASE,
        None,
    )
    .await
    .unwrap();
    id
}

fn created(o: CreateOutcome) -> TaskRow {
    match o {
        CreateOutcome::Created(r) => r,
        other => panic!("expected Created, got {other:?}"),
    }
}

async fn count(w: &World, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(&w.pool).await.unwrap()
}

#[tokio::test]
async fn a_bound_call_copies_the_tasks_scope_and_root_and_records_the_subject() {
    let w = world().await;
    let t = capability_task(&w, w.subject, "echo", "Eng-1", 600).await;
    set_scope(&w, t.id.0).await;
    let run_id = Uuid::new_v4();
    // Asks for more time than the bound task has left: capped at the task's deadline.
    let call = created(bound_start(&w, run_id, &binding(&t), 3600).await);
    let (scope, root, parent): (Option<Value>, Option<Uuid>, Option<Uuid>) = sqlx::query_as(
        "SELECT target_scope, target_scope_root, parent_task_id FROM task WHERE id = $1",
    )
    .bind(call.id.0)
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(scope, Some(scope_json_as_stored(&w, t.id.0).await));
    assert_eq!(root, Some(t.id.0));
    assert_eq!(parent, None, "a bound call is not a child of the task");
    assert_eq!(call.principal.0, w.key, "the call stays the key user's");
    let bound_deadline = task::get_task(&w.pool, t.id)
        .await
        .unwrap()
        .unwrap()
        .deadline_at;
    assert!(
        call.deadline_at <= bound_deadline,
        "the call never outlives its task"
    );
    let run = agent_run::get_api_run(&w.pool, run_id, w.key)
        .await
        .unwrap()
        .unwrap()
        .row;
    assert_eq!(run.subject_principal, Some(w.subject));
    assert_eq!(run.bound_task_id, Some(t.id.0));
    assert_eq!(run.bound_task_capability.as_deref(), Some("echo"));
    assert_eq!(run.bound_task_external_id.as_deref(), Some("Eng-1"));
    assert_eq!(run.binding(), Some((t.id.0, w.subject)));
    // Candidate lookup: case-insensitive, of that capability only.
    let found = task::bound_candidate(&w.pool, "echo", "eng-1")
        .await
        .unwrap();
    assert_eq!(
        found,
        Some((t.id.0, w.subject, "Eng-1".to_string())),
        "matched case-insensitively, the stored spelling returned"
    );
    assert!(task::bound_candidate(&w.pool, "other", "Eng-1")
        .await
        .unwrap()
        .is_none());
}

async fn scope_json_as_stored(w: &World, id: Uuid) -> Value {
    sqlx::query_scalar("SELECT target_scope FROM task WHERE id = $1")
        .bind(id)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn an_unscoped_bound_task_gives_an_unscoped_call() {
    let w = world().await;
    let t = capability_task(&w, w.subject, "echo", "Eng-2", 600).await;
    let call = created(bound_start(&w, Uuid::new_v4(), &binding(&t), 60).await);
    assert!(task::target_scope_of(&w.pool, call.id)
        .await
        .unwrap()
        .is_none());
}

async fn rows(w: &World) -> (i64, i64) {
    (
        count(w, "SELECT count(*) FROM task WHERE source = 'agent'").await,
        count(w, "SELECT count(*) FROM agent_run").await,
    )
}

#[tokio::test]
async fn a_bound_start_on_an_ended_or_foreign_task_writes_nothing() {
    let w = world().await;
    let run_id = Uuid::new_v4();
    let cases: [(&str, &str); 4] = [
        ("cancelled", "UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'system:x', cancel_reason = 'cancelled' WHERE id = $1"),
        ("past deadline", "UPDATE task SET deadline_at = now() - interval '1 second' WHERE id = $1"),
        ("subject disabled", r#"UPDATE "user" SET status = 'disabled' WHERE id = (SELECT principal FROM task WHERE id = $1)"#),
        ("a job task", "UPDATE task SET source = 'job', external_id = 'job:' || id, external_key = 'job:' || id WHERE id = $1"),
    ];
    for (i, (what, sql)) in cases.iter().enumerate() {
        let owner = insert_user(&w.pool, &format!("s{i}"), None, "active").await;
        let t = capability_task(&w, owner, "echo", &format!("E-{i}"), 600).await;
        sqlx::query(sql)
            .bind(t.id.0)
            .execute(&w.pool)
            .await
            .unwrap();
        let before = rows(&w).await;
        let out = bound_start(&w, run_id, &binding(&t), 60).await;
        assert!(
            matches!(out, CreateOutcome::ParentNotRunning),
            "{what}: {out:?}"
        );
        assert_eq!(rows(&w).await, before, "{what}: nothing written");
    }
    // The same run id (an idempotency key) against a running task: created, so the key was not burned.
    let t = capability_task(&w, w.subject, "echo", "E-ok", 600).await;
    created(bound_start(&w, run_id, &binding(&t), 60).await);
}

#[tokio::test]
async fn a_bound_call_makes_a_later_scope_too_late() {
    let w = world().await;
    let bound = capability_task(&w, w.subject, "echo", "Late-1", 3600).await;
    let twin = capability_task(&w, w.subject, "echo", "Late-2", 3600).await;
    created(bound_start(&w, Uuid::new_v4(), &binding(&bound), 60).await);
    // Ending the call does not change it: the call was an unscoped sibling.
    sqlx::query("UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'system:x', cancel_reason = 'cancelled' WHERE source = 'agent'")
        .execute(&w.pool)
        .await
        .unwrap();
    let s = scope();
    let check = |t: &TaskRow| {
        let link = ParentLink {
            id: t.id,
            capability: "echo",
            max_children: 5,
            max_nested_calls: 100,
            min_remaining_secs: 30,
            scope: ScopeStart::Set(&s),
        };
        let (pool, subject, conv) = (w.pool.clone(), w.subject, w.conv);
        async move {
            task::precheck_parent(&pool, PrincipalId(subject), conv, "chan-1", "c1", &link)
                .await
                .unwrap()
        }
    };
    assert!(matches!(
        check(&bound).await,
        Err(CreateOutcome::TargetScopeTooLate)
    ));
    assert!(
        check(&twin).await.is_ok(),
        "no bound call: the scope may still be set"
    );
}

#[tokio::test]
async fn the_api_cap_counts_a_bound_call_for_its_subject() {
    let w = world().await;
    let t = capability_task(&w, w.subject, "echo", "Cap-1", 3600).await;
    for _ in 0..2 {
        unbound_run(&w, w.key).await;
    }
    for _ in 0..3 {
        created(bound_start(&w, Uuid::new_v4(), &binding(&t), 60).await);
    }
    unbound_run(&w, w.subject).await;
    assert_eq!(
        agent_run::count_active_api_runs(&w.pool, w.key)
            .await
            .unwrap(),
        2
    );
    assert_eq!(
        agent_run::count_active_api_runs(&w.pool, w.subject)
            .await
            .unwrap(),
        4
    );
}

#[tokio::test]
async fn a_bound_calls_watch_query_fails_when_the_task_or_subject_stops() {
    let w = world().await;
    let t = capability_task(&w, w.subject, "echo", "W-1", 3600).await;
    let call = created(bound_start(&w, Uuid::new_v4(), &binding(&t), 60).await);
    let plain = unbound_run(&w, w.key).await;
    let live = |b: Option<(Uuid, Uuid)>, id: Uuid| {
        let pool = w.pool.clone();
        let key = w.key;
        async move {
            task::bound_call_live(&pool, TaskId(id), PrincipalId(key), b)
                .await
                .unwrap()
        }
    };
    let b = Some((t.id.0, w.subject));
    assert!(live(b, call.id.0).await);
    assert!(live(None, plain).await);
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(w.subject)
        .execute(&w.pool)
        .await
        .unwrap();
    assert!(!live(b, call.id.0).await, "subject disabled");
    sqlx::query(r#"UPDATE "user" SET status = 'active' WHERE id = $1"#)
        .bind(w.subject)
        .execute(&w.pool)
        .await
        .unwrap();
    assert!(live(b, call.id.0).await);
    task::cancel_task_as(&w.pool, t.id, PrincipalId(w.subject), "test")
        .await
        .unwrap();
    assert!(!live(b, call.id.0).await, "bound task cancelled");
    assert!(live(None, plain).await, "an unbound row is unaffected");
    assert_eq!(
        live(None, call.id.0).await,
        task::task_live_and_principal_active(&w.pool, call.id, PrincipalId(w.key))
            .await
            .unwrap()
    );
}

async fn bound_egress(w: &World, run: Uuid, job: Uuid, principal: Uuid) {
    sqlx::query(
        "INSERT INTO egress_workload (job_id, principal, agent_run_id) VALUES ($1, $2, $3)",
    )
    .bind(job)
    .bind(principal)
    .bind(run)
    .execute(&w.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO egress_event (source, scope, entry, dest, reason, count, principal, job_id, agent_run_id, first_seen, last_seen) \
         VALUES ('broker', $1, 'e', 'd:443', 'out_of_scope', 1, $2, $3, $4, now(), now())",
    )
    .bind(format!("job:{job}"))
    .bind(principal)
    .bind(job)
    .bind(run)
    .execute(&w.pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn erase_runs_of_subject_deletes_only_the_bound_calls_rows() {
    let w = world().await;
    let t = capability_task(&w, w.subject, "echo", "Eg-1", 3600).await;
    let bound_run = Uuid::new_v4();
    created(bound_start(&w, bound_run, &binding(&t), 60).await);
    let plain = unbound_run(&w, w.key).await;
    bound_egress(&w, bound_run, Uuid::new_v4(), w.key).await;
    bound_egress(&w, plain, Uuid::new_v4(), w.key).await;
    let mut tx = w.pool.begin().await.unwrap();
    let removed = kubeclaw_store::egress::erase_runs_of_subject(&mut tx, w.subject)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(removed, 2);
    let left: Vec<Option<Uuid>> = sqlx::query_scalar(
        "SELECT agent_run_id FROM egress_event UNION ALL SELECT agent_run_id FROM egress_workload",
    )
    .fetch_all(&w.pool)
    .await
    .unwrap();
    assert_eq!(left, vec![Some(plain), Some(plain)]);
}

#[tokio::test]
async fn a_bound_calls_conversation_is_erasable_for_its_subject() {
    let w = world().await;
    let t = capability_task(&w, w.subject, "echo", "Cv-1", 3600).await;
    let run_id = Uuid::new_v4();
    created(bound_start(&w, run_id, &binding(&t), 60).await);
    let plain = unbound_run(&w, w.key).await;
    let conv_of = |id: Uuid| {
        let pool = w.pool.clone();
        async move {
            sqlx::query_scalar::<_, Uuid>("SELECT conversation_id FROM agent_run WHERE id = $1")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    let (bound_conv, plain_conv) = (conv_of(run_id).await, conv_of(plain).await);
    let ids = conversation::erasable_conversation_ids(&w.pool, w.subject, None)
        .await
        .unwrap();
    assert!(
        ids.contains(&bound_conv) && !ids.contains(&plain_conv),
        "{ids:?}"
    );
    assert!(
        conversation::still_erasable(&w.pool, w.subject, bound_conv, None)
            .await
            .unwrap()
    );
    assert!(
        !conversation::still_erasable(&w.pool, w.subject, plain_conv, None)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn erasing_the_subject_removes_its_bound_runs_and_scrubs_their_tasks() {
    let w = world().await;
    let t = capability_task(&w, w.subject, "echo", "Er-1", 3600).await;
    let run_id = Uuid::new_v4();
    let call = created(bound_start(&w, run_id, &binding(&t), 60).await);
    let plain = unbound_run(&w, w.key).await;
    bound_egress(&w, run_id, Uuid::new_v4(), w.key).await;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(w.subject)
        .execute(&w.pool)
        .await
        .unwrap();
    let c = erase_principal_rows(&w.pool, w.subject, PrincipalId(w.key), "test")
        .await
        .unwrap();
    assert_eq!(
        c.agent_runs_removed, 1,
        "the bound run goes with its subject"
    );
    assert!(c.egress_rows_removed >= 2);
    assert_eq!(
        count(
            &w,
            &format!("SELECT count(*) FROM agent_run WHERE id = '{run_id}'")
        )
        .await,
        0
    );
    assert_eq!(
        count(
            &w,
            &format!("SELECT count(*) FROM agent_run WHERE id = '{plain}'")
        )
        .await,
        1,
        "the key user's own run stays"
    );
    let scrubbed = task::get_task(&w.pool, call.id).await.unwrap().unwrap();
    assert_eq!(scrubbed.description, "[erased]");
    assert_ne!(
        scrubbed.status,
        task::TaskStatus::Running,
        "the call's task was cancelled"
    );
    let again = erase_principal_rows(&w.pool, w.subject, PrincipalId(w.key), "test")
        .await
        .unwrap();
    assert_eq!(
        (again.agent_runs_removed, again.egress_rows_removed),
        (0, 0),
        "a second erase is a no-op"
    );
}

#[tokio::test]
async fn a_bound_start_at_the_callers_running_cap_writes_nothing() {
    let w = world().await;
    let t = capability_task(&w, w.subject, "echo", "CapR-1", 3600).await;
    unbound_run(&w, w.key).await;
    let before = rows(&w).await;
    let run_id = Uuid::new_v4();
    let out = bound_start_capped(&w, run_id, &binding(&t), 60, 1).await;
    assert!(matches!(out, CreateOutcome::TaskLimit), "{out:?}");
    assert_eq!(rows(&w).await, before, "no born-cancelled row, no run row");
    // The id was not burned: the same run id starts once the cap allows it.
    created(bound_start(&w, run_id, &binding(&t), 60).await);
}

//! Guarded transcript, task, run and approval writers (docs/specs/2026-12-11-v2-coordinator-ha.md section 8 item 13, W12 to W23):
//! a write carrying a stale `Fence` writes nothing and fails `Fenced`; the current fence, no fence and a turn without a row write as
//! before. The usage ledger is class X (W45): a fenced turn's recorded call still lands.

use kubeclaw_store::agent_run::{self, NewRun, RunStatus, StartedBy};
use kubeclaw_store::approval_request::{self, ApprovalAudit, NewApproval};
use kubeclaw_store::attachment::{store_outbound_attachments, NewOutboundBlob};
use kubeclaw_store::conversation::{self, load_or_create_conversation, ConversationId, NewUserRow};
use kubeclaw_store::fence::{is_fenced, Fence};
use kubeclaw_store::task::{self, CreateOutcome, InjectOutcome, NewTask, TaskId};
use kubeclaw_store::task_group;
use kubeclaw_store::turn::{self, NewTurn, TurnKind, TurnLink};
use kubeclaw_store::usage;
use kubeclaw_store::PrincipalId;
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use serde_json::{json, Value};
use sha2::Digest;
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

const LEASE: Duration = Duration::from_secs(60);
const A: Uuid = Uuid::from_u128(1);
const B: Uuid = Uuid::from_u128(2);

struct World {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    user: Uuid,
    conv: ConversationId,
    turn: Uuid,
}

async fn world() -> World {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "c1", "none").await;
    let user = insert_user(&pool, "alice", None, "active").await;
    let conv = load_or_create_conversation(&pool, "c1", "room")
        .await
        .unwrap();
    let turn = Uuid::new_v4();
    let row = NewTurn {
        id: turn,
        kind: TurnKind::Inbound,
        channel_instance_id: "c1".into(),
        conversation_ref: "room".into(),
        principal_id: user,
        conversation_id: Some(conv.0),
        source_ref: None,
        payload: Some(json!({"text": "hello"})),
        owner: A,
        lease: LEASE,
        resume: None,
        admitted_by: None,
        owner_subject: None,
    };
    let mut conn = pool.acquire().await.unwrap();
    turn::insert_running(&mut conn, &row).await.unwrap();
    drop(conn);
    World {
        pool,
        _g: g,
        user,
        conv,
        turn,
    }
}

/// Who runs the writers: A (the original owner, execution 0), or B after taking the turn over (execution 1).
#[derive(Clone, Copy)]
enum Who {
    A,
    B,
}

impl Who {
    fn fence(self, w: &World) -> Fence {
        match self {
            Who::A => Fence::fresh(w.turn, A),
            Who::B => Fence {
                turn: w.turn,
                owner: B,
                execution: 1,
            },
        }
    }
    fn link(self, w: &World) -> TurnLink {
        let f = self.fence(w);
        TurnLink {
            id: w.turn,
            kind: TurnKind::Inbound,
            started_via: None,
            owner: f.owner,
            execution: f.execution,
        }
    }
}

async fn take_over_by_b(w: &World) {
    assert!(turn::take_over(&w.pool, w.turn, B, LEASE).await.unwrap());
}

fn sha(bytes: &[u8]) -> String {
    format!("{:x}", sha2::Sha256::digest(bytes))
}

fn text(t: &str) -> Value {
    json!([{"type": "text", "text": t}])
}

async fn finished_job(w: &World) -> TaskId {
    let id = Uuid::new_v4();
    let ext = task::job_external_id(id);
    let created = task::create_task(
        &w.pool,
        &NewTask {
            scope_from: None,
            budget: None,
            max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
            chain_depth: 0,
            source: "job",
            id: Some(id),
            global_cap: Some(1000),
            capability: "scan",
            external_id: &ext,
            principal: PrincipalId(w.user),
            channel_instance: "c1",
            conversation_ref: "room",
            conversation_id: w.conv.0,
            origin_turn_id: "t1",
            description: "background tool x",
            deadline_seconds: 3600,
            refuse: None,
            origin_tool: None,
            parent: None,
        },
    )
    .await
    .unwrap();
    let CreateOutcome::Created(row) = created else {
        panic!("{created:?}")
    };
    sqlx::query(
        "UPDATE task SET status = 'completed', ended_at = now(), delivery_status = 'pending', next_attempt_at = now(), \
                result_is_error = false, result_preview = 'ok', result_content = '[{\"type\":\"text\",\"text\":\"r\"}]'::jsonb \
         WHERE id = $1",
    )
    .bind(row.id.0)
    .execute(&w.pool)
    .await
    .unwrap();
    row.id
}

fn new_approval(w: &World) -> NewApproval {
    NewApproval {
        id: Uuid::new_v4(),
        principal: w.user,
        turn_id: w.turn.to_string(),
        channel_instance: "c1".into(),
        conversation_ref: "room".into(),
        tool: "mail/send".into(),
        source: json!({"kind": "capability", "capability": "mail"}),
        reasons: json!([{"kind": "approval_tools"}]),
        rewritten_by: None,
        arguments_sha256: "ab".repeat(32),
        rationale: None,
        expires_at: chrono::Utc::now() + chrono::Duration::minutes(5),
        required_resources: None,
        channel_code_hash: None,
        owner_subject: None,
    }
}

fn new_run(w: &World) -> NewRun {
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
        mode: "foreground".into(),
        principal: w.user,
        conversation_id: w.conv.0,
        channel_instance_id: "c1".into(),
        conversation_ref: "room".into(),
        parent_turn_id: w.turn.to_string(),
        parent_tool_use_id: "tu-1".into(),
        task_id: None,
        status: RunStatus::Running,
        profile_snapshot: json!({"name": "general"}),
        effective_tools: json!(["echo"]),
        model: None,
        task_text: "look into it".into(),
    }
}

/// What each writer needs to exist beforehand (made with unfenced writers).
struct Fx {
    asst: i64,
    task: TaskId,
    group: Uuid,
    members: [TaskId; 2],
    approval: NewApproval,
}

async fn fixtures(w: &World) -> Fx {
    let asst = conversation::append_message(&w.pool, w.conv, "assistant", &text("earlier"), None)
        .await
        .unwrap();
    let task = finished_job(w).await;
    let members = [finished_job(w).await, finished_job(w).await];
    let task_group::JoinOutcome::Joined { group } = task_group::join_group(
        &w.pool,
        PrincipalId(w.user),
        "c1",
        "room",
        w.conv,
        &members,
        3600,
    )
    .await
    .unwrap() else {
        panic!("join")
    };
    task_group::mark_ready_groups(&w.pool, 20).await.unwrap();
    let approval = new_approval(w);
    approval_request::insert(&w.pool, &approval).await.unwrap();
    Fx {
        asst,
        task,
        group,
        members,
        approval,
    }
}

fn pair(ids: &[TaskId]) -> (Value, Vec<Value>) {
    let uses: Vec<_> = ids
        .iter()
        .map(|i| json!({"type": "tool_use", "id": format!("toolu_{}", i.0.simple()), "name": "kubeclaw/task_result", "input": {}}))
        .collect();
    let results: Vec<_> = ids
        .iter()
        .map(|i| json!([{"type": "tool_result", "tool_use_id": format!("toolu_{}", i.0.simple()), "content": "r", "is_error": false}]))
        .collect();
    (json!(uses), results)
}

/// Every writer once. `f` goes to the writers that take a fence, `link` to the ones that take a `TurnLink`.
async fn run_all(
    w: &World,
    fx: &Fx,
    f: Option<&Fence>,
    link: Option<TurnLink>,
) -> Vec<(&'static str, anyhow::Result<()>)> {
    let p = &w.pool;
    let conv = w.conv;
    let mut out: Vec<(&'static str, anyhow::Result<()>)> = Vec::new();
    out.push((
        "append_message_fenced",
        conversation::append_message_fenced(p, conv, "assistant", &text("x"), None, None, f)
            .await
            .map(|_| ()),
    ));
    out.push((
        "finish_assistant_rows",
        conversation::finish_assistant_rows(p, conv, &[], &text("final"), None, Some("sum"), f)
            .await
            .map(|_| ()),
    ));
    out.push((
        "set_delivered_summary",
        conversation::set_delivered_summary(p, conv, fx.asst, "delivered", f)
            .await
            .map(|_| ()),
    ));
    let epoch: i32 = sqlx::query_scalar("SELECT retraction_epoch FROM conversation WHERE id = $1")
        .bind(conv.0)
        .fetch_one(p)
        .await
        .unwrap();
    out.push((
        "insert_summary_if_newer",
        conversation::insert_summary_if_newer(p, conv, "summary", fx.asst, 10, &[], epoch, f)
            .await
            .map(|_| ()),
    ));
    let tool = json!([{"type": "tool_result", "tool_use_id": "tu-dangling", "content": "x", "is_error": true}]);
    out.push((
        "insert_tool_result_unless_answered",
        conversation::insert_tool_result_unless_answered(p, conv, &tool, "tu-dangling", 0, f)
            .await
            .map(|_| ()),
    ));
    let content = text("user text");
    let row = NewUserRow {
        conversation: conv,
        instance: "c1",
        conversation_ref: "room",
        content: &content,
        attachment_shas: &[],
        native_identity: None,
        anonymous_inbound: false,
        sender_principal: None,
        native_message_id: None,
        retained: &[],
    };
    out.push((
        "append_user_row_for_turn",
        conversation::append_user_row_for_turn(p, row, link.clone())
            .await
            .map(|_| ()),
    ));
    out.push((
        "store_outbound_attachments",
        store_outbound_attachments(
            p,
            "c1",
            fx.asst,
            &[NewOutboundBlob {
                sha256: &sha(b"abc"),
                mime: "image/png",
                bytes: b"abc",
            }],
            f,
        )
        .await
        .map(|_| ()),
    ));
    let (a, t) = pair(&[fx.task]);
    out.push((
        "inject_result",
        task::inject_result(p, fx.task, conv, &a, &t[0], None, link.clone())
            .await
            .and_then(injected),
    ));
    let (a, t) = pair(&fx.members);
    let members: Vec<_> = fx.members.iter().map(|m| (*m, None)).collect();
    out.push((
        "inject_group_results",
        task_group::inject_group_results(p, fx.group, conv, &members, &[], &a, &t, link)
            .await
            .and_then(injected),
    ));
    let ext = Uuid::new_v4().to_string();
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
        principal: PrincipalId(w.user),
        channel_instance: "c1",
        conversation_ref: "room",
        conversation_id: conv.0,
        origin_turn_id: "t1",
        description: "d",
        deadline_seconds: 3600,
        refuse: None,
        origin_tool: None,
        parent: None,
    };
    out.push((
        "create_task_for_turn",
        task::create_task_for_turn(p, &new, f)
            .await
            .and_then(|o| match o {
                CreateOutcome::Created(_) => Ok(()),
                other => Err(anyhow::anyhow!("{other:?}")),
            }),
    ));
    out.push((
        "agent_run::insert",
        agent_run::insert(p, &new_run(w), A, LEASE, f)
            .await
            .map(|_| ()),
    ));
    let approval = new_approval(w);
    let mut conn = p.acquire().await.unwrap();
    out.push((
        "approval_request::insert_in",
        approval_request::insert_in(&mut conn, &approval, None, false, f).await,
    ));
    drop(conn);
    let audit = ApprovalAudit {
        principal: w.user,
        qualified_tool: "mail/send",
        reason: "approved",
        turn_id: &w.turn.to_string(),
        via: "test",
        rationale: None,
        agent_run: None,
    };
    out.push((
        "resolve_with_audit_by",
        approval_request::resolve_with_audit_by(
            p,
            fx.approval.id,
            "approved",
            "channel",
            &audit,
            None,
            f,
        )
        .await
        .and_then(|ok| {
            anyhow::ensure!(ok, "not pending");
            Ok(())
        }),
    ));
    out
}

fn injected(o: InjectOutcome) -> anyhow::Result<()> {
    match o {
        InjectOutcome::Injected { .. } => Ok(()),
        other => Err(anyhow::anyhow!("{other:?}")),
    }
}

/// Row counts and the state the writers change, as one comparable string.
async fn snapshot(w: &World, fx: &Fx) -> String {
    let counts: (i64, i64, i64, i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM message), (SELECT count(*) FROM task), (SELECT count(*) FROM agent_run), \
                (SELECT count(*) FROM approval_request), (SELECT count(*) FROM conversation_summary), \
                (SELECT count(*) FROM blob), (SELECT count(*) FROM authz_audit)",
    )
    .fetch_one(&w.pool)
    .await
    .unwrap();
    let state: String = sqlx::query_scalar(
        "SELECT concat_ws('|', \
            (SELECT delivery_status FROM task WHERE id = $1), \
            (SELECT status FROM task_group WHERE id = $2), \
            (SELECT state FROM approval_request WHERE id = $3), \
            (SELECT coalesce(delivered_summary, '') FROM message WHERE id = $4), \
            (SELECT row_to_json(t)::text FROM turn t WHERE id = $5))",
    )
    .bind(fx.task.0)
    .bind(fx.group)
    .bind(fx.approval.id)
    .bind(fx.asst)
    .bind(w.turn)
    .fetch_one(&w.pool)
    .await
    .unwrap();
    format!("{counts:?} {state}")
}

#[tokio::test]
async fn a_fenced_turn_creates_no_message_task_run_or_approval_rows() {
    let w = world().await;
    let fx = fixtures(&w).await;
    take_over_by_b(&w).await;
    let before = snapshot(&w, &fx).await;
    let f = Who::A.fence(&w);
    let results = run_all(&w, &fx, Some(&f), Some(Who::A.link(&w))).await;
    for (name, r) in &results {
        match r {
            Err(e) => assert!(is_fenced(e), "{name}: {e:#}"),
            Ok(()) => panic!("{name}: a stale fence wrote"),
        }
    }
    assert_eq!(
        snapshot(&w, &fx).await,
        before,
        "a fenced write changed the database"
    );
}

#[tokio::test]
async fn the_same_writers_pass_with_the_current_fence() {
    let w = world().await;
    let fx = fixtures(&w).await;
    take_over_by_b(&w).await;
    let counts = |s: &str| s.split(')').next().unwrap().to_string();
    let before = snapshot(&w, &fx).await;
    let f = Who::B.fence(&w);
    for (name, r) in run_all(&w, &fx, Some(&f), Some(Who::B.link(&w))).await {
        r.unwrap_or_else(|e| panic!("{name}: {e:#}"));
    }
    let after = snapshot(&w, &fx).await;
    assert_ne!(counts(&after), counts(&before));
    let (m, t, r, a): (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM message), (SELECT count(*) FROM task), (SELECT count(*) FROM agent_run), \
                (SELECT count(*) FROM approval_request)",
    )
    .fetch_one(&w.pool)
    .await
    .unwrap();
    // Messages: append, final, tool result, user row, inject pair, group assistant + 2 tool rows over the 1 fixture row.
    assert_eq!((m, t, r, a), (1 + 1 + 1 + 1 + 1 + 2 + 3, 3 + 1, 1, 2));
}

#[tokio::test]
async fn the_same_writers_write_as_before_with_no_fence_and_with_an_absent_turn_row() {
    // No fence at all: the old behaviour.
    let w = world().await;
    let fx = fixtures(&w).await;
    for (name, r) in run_all(&w, &fx, None, None).await {
        r.unwrap_or_else(|e| panic!("none, {name}: {e:#}"));
    }
    // A fence for a turn id with no row (a key-only admission): passes.
    let w = world().await;
    let fx = fixtures(&w).await;
    let ghost = Uuid::new_v4();
    let f = Fence::fresh(ghost, A);
    let link = TurnLink {
        id: ghost,
        kind: TurnKind::Inbound,
        started_via: None,
        owner: A,
        execution: 0,
    };
    for (name, r) in run_all(&w, &fx, Some(&f), Some(link)).await {
        r.unwrap_or_else(|e| panic!("absent row, {name}: {e:#}"));
    }
}

#[tokio::test]
async fn a_fenced_user_row_append_leaves_the_payload_and_resume_record_untouched() {
    let w = world().await;
    take_over_by_b(&w).await;
    let before =
        sqlx::query_scalar::<_, String>("SELECT row_to_json(t)::text FROM turn t WHERE id = $1")
            .bind(w.turn)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    let content = text("user text");
    let row = NewUserRow {
        conversation: w.conv,
        instance: "c1",
        conversation_ref: "room",
        content: &content,
        attachment_shas: &[],
        native_identity: None,
        anonymous_inbound: false,
        sender_principal: None,
        native_message_id: None,
        retained: &[],
    };
    let err = conversation::append_user_row_for_turn(&w.pool, row, Some(Who::A.link(&w)))
        .await
        .unwrap_err();
    assert!(is_fenced(&err), "{err:#}");
    let after = turn::get(&w.pool, w.turn).await.unwrap().unwrap();
    assert!(after.payload.is_some(), "the payload was nulled");
    assert!(after.resume.is_none(), "a resume record was written");
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT row_to_json(t)::text FROM turn t WHERE id = $1")
            .bind(w.turn)
            .fetch_one(&w.pool)
            .await
            .unwrap(),
        before
    );
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM message")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(n, 0, "the user row was stored");
}

#[tokio::test]
async fn a_fenced_inject_result_leaves_the_task_pending() {
    let w = world().await;
    let id = finished_job(&w).await;
    take_over_by_b(&w).await;
    let (a, t) = pair(&[id]);
    let err = task::inject_result(&w.pool, id, w.conv, &a, &t[0], None, Some(Who::A.link(&w)))
        .await
        .unwrap_err();
    assert!(is_fenced(&err), "{err:#}");
    let status: String = sqlx::query_scalar("SELECT delivery_status FROM task WHERE id = $1")
        .bind(id.0)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(status, "pending");
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM message")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(n, 0, "a transcript pair was stored");
}

#[tokio::test]
async fn a_fenced_turns_usage_record_still_lands() {
    // Class X (W45): an in-flight call's tokens are real cost, so the ledger takes no fence.
    let w = world().await;
    take_over_by_b(&w).await;
    let row = usage::Row {
        principal: w.user,
        channel_instance_id: Some("c1".into()),
        conversation_id: Some(w.conv.0),
        turn_id: Some(w.turn),
        agent_run_id: None,
        source: usage::Source::Turn,
        via: None,
        model: "m".into(),
        input_tokens: 10,
        cache_creation_tokens: 0,
        cache_read_tokens: 0,
        output_tokens: 5,
        cost_microusd: Some(7),
    };
    usage::record(&w.pool, &row).await.unwrap();
    let (ledger, daily): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM llm_usage WHERE turn_id = $1), (SELECT coalesce(sum(calls), 0)::bigint FROM llm_usage_daily)",
    )
    .bind(w.turn)
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!((ledger, daily), (1, 1));
}

/// Holds an uncommitted `take_over` by B, starts `write` as turn A (carrying its stale link), asserts it BLOCKS behind the taker, then
/// commits and returns the write's result: it must be `Fenced`, with nothing written.
async fn waits_behind_a_taker<F, Fut>(w: &World, write: F) -> anyhow::Result<()>
where
    F: FnOnce(PgPool) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<()>> + Send + 'static,
{
    let mut taker = w.pool.begin().await.unwrap();
    assert!(turn::take_over(&mut *taker, w.turn, B, LEASE)
        .await
        .unwrap());
    let h = tokio::spawn(write(w.pool.clone()));
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(!h.is_finished(), "the write did not wait for the taker");
    taker.commit().await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), h)
        .await
        .expect("the write finishes once the taker commits")
        .unwrap()
}

async fn message_count(w: &World) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM message")
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn an_inject_result_that_waits_behind_a_taker_is_fenced_and_writes_nothing() {
    let w = world().await;
    let id = finished_job(&w).await;
    let link = Who::A.link(&w);
    let conv = w.conv;
    let (a, t) = pair(&[id]);
    let err = waits_behind_a_taker(&w, move |pool| async move {
        task::inject_result(&pool, id, conv, &a, &t[0], None, Some(link))
            .await
            .and_then(injected)
    })
    .await
    .unwrap_err();
    assert!(is_fenced(&err), "{err:#}");
    let status: String = sqlx::query_scalar("SELECT delivery_status FROM task WHERE id = $1")
        .bind(id.0)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(status, "pending");
    assert_eq!(message_count(&w).await, 0, "a transcript pair was stored");
}

#[tokio::test]
async fn an_inject_group_results_that_waits_behind_a_taker_is_fenced_and_writes_nothing() {
    let w = world().await;
    let fx = fixtures(&w).await;
    let base = message_count(&w).await;
    let link = Who::A.link(&w);
    let (conv, group, members) = (w.conv, fx.group, fx.members);
    let (a, t) = pair(&members);
    let err = waits_behind_a_taker(&w, move |pool| async move {
        let ms: Vec<_> = members.iter().map(|m| (*m, None)).collect();
        task_group::inject_group_results(&pool, group, conv, &ms, &[], &a, &t, Some(link))
            .await
            .and_then(injected)
    })
    .await
    .unwrap_err();
    assert!(is_fenced(&err), "{err:#}");
    assert_eq!(
        message_count(&w).await,
        base,
        "a transcript pair was stored"
    );
    let pending: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM task WHERE delivery_status = 'pending' AND id = ANY($1)",
    )
    .bind(members.iter().map(|m| m.0).collect::<Vec<_>>())
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(pending, 2, "a member was delivered");
}

#[tokio::test]
async fn an_append_user_row_for_turn_that_waits_behind_a_taker_is_fenced_and_writes_nothing() {
    let w = world().await;
    let link = Who::A.link(&w);
    let conv = w.conv;
    let err = waits_behind_a_taker(&w, move |pool| async move {
        let content = text("user text");
        let row = NewUserRow {
            conversation: conv,
            instance: "c1",
            conversation_ref: "room",
            content: &content,
            attachment_shas: &[],
            native_identity: None,
            anonymous_inbound: false,
            sender_principal: None,
            native_message_id: None,
            retained: &[],
        };
        conversation::append_user_row_for_turn(&pool, row, Some(link))
            .await
            .map(|_| ())
    })
    .await
    .unwrap_err();
    assert!(is_fenced(&err), "{err:#}");
    assert_eq!(message_count(&w).await, 0, "the user row was stored");
    let after = turn::get(&w.pool, w.turn).await.unwrap().unwrap();
    assert!(after.payload.is_some(), "the payload was nulled");
    assert!(after.resume.is_none(), "a resume record was written");
    assert_eq!((after.owner_instance, after.execution), (B, 1));
}

//! The model tools of G5b (docs/specs/2026-10-06-v2-background-tasks.md §11.1): `kubeclaw/list_tasks` and
//! `kubeclaw/cancel_task`, called directly and through a real `run_turn` (authorization).
mod common;

use common::*;
use kubeclaw_coordinator::llm::FakeLlm;
use kubeclaw_coordinator::task::tools::{
    CancelTaskBuiltin, ListTasksBuiltin, CANCEL_TASK_TOOL, LIST_TASKS_TOOL,
};
use kubeclaw_coordinator::task::{task_tick_and_wait, NO_SUCH_TASK};
use kubeclaw_coordinator::turn::tools::{authorize_tool, visible_tool_list};
use kubeclaw_coordinator::turn::tools::{BuiltinTool, CallMeta};
use kubeclaw_coordinator::{run_turn, FakeCapability, TurnContext};
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_store::conversation::{load_or_create_conversation, ConversationId};
use kubeclaw_store::task::{self, CompleteOutcome, DeliveryStatus, TaskStatus};
use kubeclaw_store::PrincipalId;
use kubeclaw_test_support::fixtures::widen_unverified_ceiling;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::Arc;

struct T {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    alice: PrincipalId,
    bob: PrincipalId,
    conv: ConversationId,
}

async fn world() -> T {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let tw = task_world(&pool, json!({"tasks": true}), true).await;
    let bob = insert_user(&pool, "bob").await;
    T {
        pool,
        _g: g,
        alice: tw.principal,
        bob,
        conv: tw.conv,
    }
}

/// A task of `echo` on `chan-1` (the shared `common::create_task_row`); `refuse` makes it born cancelled.
async fn make(
    t: &T,
    who: PrincipalId,
    conv_ref: &str,
    ext: &str,
    refuse: Option<&'static str>,
) -> task::TaskRow {
    create_task_row(&t.pool, who, "chan-1", conv_ref, "echo", ext, refuse).await
}

fn ctx_for(who: PrincipalId, conv_ref: &str, conv: ConversationId) -> TurnContext {
    TurnContext {
        started_via: None,
        kind: kubeclaw_coordinator::turn::TurnKind::Inbound,
        native_identity: None,
        native_message_id: None,
        origin: Default::default(),
        conversation: conv,
        principal: who,
        channel_instance: "chan-1".into(),
        conversation_ref: conv_ref.into(),
        turn_id: kubeclaw_coordinator::TurnId(uuid::Uuid::new_v4().to_string()),
    }
}

const META: CallMeta = CallMeta { group_size: 1 };

#[tokio::test]
async fn list_tasks_shows_only_this_conversations_own_tasks_and_never_a_result() {
    let t = world().await;
    let mine = make(&t, t.alice, "c1", "mine", None).await;
    let done = make(&t, t.alice, "c1", "done", None).await;
    task::complete_task(
        &t.pool,
        "capability",
        "echo",
        "done",
        &json!([{"type":"text","text":"SECRET RESULT"}]),
        false,
        task::ResultFiltered::None,
    )
    .await
    .unwrap();
    make(&t, t.alice, "c2", "other-conversation", None).await; // positive controls: these exist, and are absent below
    make(&t, t.bob, "c1", "bobs", None).await;
    let list = ListTasksBuiltin::new(t.pool.clone());
    let v = list
        .call(&ctx_for(t.alice, "c1", t.conv), json!({}), META)
        .await
        .unwrap();
    let ids: Vec<&str> = v["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids.len(), 2, "{v}");
    assert!(
        ids.contains(&mine.id.0.to_string().as_str())
            && ids.contains(&done.id.0.to_string().as_str())
    );
    assert!(!v.to_string().contains("SECRET RESULT"));
    assert_eq!(v["tasks"][0]["status"], "running", "running first");
    assert_eq!(v["truncated"], false);
    // Another principal in the same conversation sees only their own (group conversations: principal-scoped).
    let b = list
        .call(&ctx_for(t.bob, "c1", t.conv), json!({}), META)
        .await
        .unwrap();
    assert_eq!(b["tasks"].as_array().unwrap().len(), 1);
    // The cap: 51 rows => 50 + truncated.
    for i in 0..51 {
        make(&t, t.alice, "bulk", &format!("b-{i}"), Some("quota")).await; // born cancelled: no running cap
    }
    let bulk = load_or_create_conversation(&t.pool, "chan-1", "bulk")
        .await
        .unwrap();
    let v = list
        .call(&ctx_for(t.alice, "bulk", bulk), json!({}), META)
        .await
        .unwrap();
    assert_eq!(
        (v["tasks"].as_array().unwrap().len(), v["truncated"].clone()),
        (50, json!(true))
    );
}

#[tokio::test]
async fn cancel_task_is_scoped_idempotent_and_a_noop_that_keeps_a_pending_delivery() {
    let t = world().await;
    let running = make(&t, t.alice, "c1", "running", None).await;
    let cancel = CancelTaskBuiltin::new(t.pool.clone());
    let ctx = ctx_for(t.alice, "c1", t.conv);
    // Not found, wrong conversation and wrong principal are the SAME error; the row is untouched (mutation 14).
    let err = |e: anyhow::Error| e.to_string();
    let missing = err(cancel
        .call(&ctx, json!({"task_id": uuid::Uuid::new_v4()}), META)
        .await
        .unwrap_err());
    let c2 = load_or_create_conversation(&t.pool, "chan-1", "c2")
        .await
        .unwrap();
    let wrong_conv = err(cancel
        .call(
            &ctx_for(t.alice, "c2", c2),
            json!({"task_id": running.id.0}),
            META,
        )
        .await
        .unwrap_err());
    let wrong_principal = err(cancel
        .call(
            &ctx_for(t.bob, "c1", t.conv),
            json!({"task_id": running.id.0}),
            META,
        )
        .await
        .unwrap_err());
    assert_eq!(
        (
            missing.as_str(),
            wrong_conv.as_str(),
            wrong_principal.as_str()
        ),
        (NO_SUCH_TASK, NO_SUCH_TASK, NO_SUCH_TASK)
    );
    assert_eq!(
        task::get_task(&t.pool, running.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        TaskStatus::Running
    );
    // The refusal is marked user-facing (the model sees it, not `internal error`); control: a plain error is not.
    let marked = cancel.call(&ctx, json!({"task_id": uuid::Uuid::new_v4()}), META).await.unwrap_err();
    assert!(marked.downcast_ref::<kubeclaw_coordinator::turn::tools::ToolError>().is_some());
    assert!(anyhow::anyhow!(NO_SUCH_TASK).downcast_ref::<kubeclaw_coordinator::turn::tools::ToolError>().is_none());
    // A malformed id is a distinct argument error.
    assert!(err(cancel
        .call(&ctx, json!({"task_id": "nope"}), META)
        .await
        .unwrap_err())
    .contains("UUID"));
    // Extra arguments (a principal!) are dropped by serde: the pinned context decides.
    let v = cancel
        .call(
            &ctx,
            json!({"task_id": running.id.0, "principal": t.bob.0}),
            META,
        )
        .await
        .unwrap();
    assert_eq!(
        v,
        json!({"task_id": running.id.0.to_string(), "status": "cancelled", "already_finished": false})
    );
    assert_eq!(
        task::get_task(&t.pool, running.id)
            .await
            .unwrap()
            .unwrap()
            .cancelled_by,
        Some(format!("tool:{}", t.alice.0))
    );
    // Cancelling again: a no-op reporting the actual status.
    let again = cancel
        .call(&ctx, json!({"task_id": running.id.0}), META)
        .await
        .unwrap();
    assert_eq!(
        again,
        json!({"task_id": running.id.0.to_string(), "status": "cancelled", "already_finished": true})
    );
    // A FINISHED task: cancel is a no-op ("completed", never "cancelled") and the pending delivery STILL happens (mutation 13).
    let done = make(&t, t.alice, "c1", "done", None).await;
    assert!(matches!(
        task::complete_task(
            &t.pool,
            "capability",
            "echo",
            "done",
            &json!([{"type":"text","text":"r"}]),
            false
        , task::ResultFiltered::None)
        .await
        .unwrap(),
        CompleteOutcome::Completed(_)
    ));
    let v = cancel
        .call(&ctx, json!({"task_id": done.id.0}), META)
        .await
        .unwrap();
    assert_eq!(
        v,
        json!({"task_id": done.id.0.to_string(), "status": "completed", "already_finished": true})
    );
    let row = task::get_task(&t.pool, done.id).await.unwrap().unwrap();
    assert_eq!(
        (row.status, row.delivery),
        (TaskStatus::Completed, DeliveryStatus::Pending)
    );
    // ...and a worker tick really delivers it afterwards.
    let llm = Arc::new(FakeLlm::scripted(vec![vec![
        kubeclaw_coordinator::llm::StreamEvent::TextDelta("ok".into()),
        kubeclaw_coordinator::llm::StreamEvent::End {
            stop_reason: "end_turn".into(),
        },
    ]]));
    let deps = Arc::new(rich_deps(
        t.pool.clone(),
        llm,
        Arc::new(FakeCapability::new(vec![], HashMap::new())),
        Arc::new(RecordingSink::default()),
    ));
    let outcomes = task_tick_and_wait(&deps).await;
    assert_eq!(outcomes.len(), 1);
    assert_eq!(
        task::get_task(&t.pool, done.id)
            .await
            .unwrap()
            .unwrap()
            .delivery,
        DeliveryStatus::Delivered
    );
}

/// The tools are gated like every built-in: `authorize(invoke, tool:kubeclaw/list_tasks)` under grants ∩ ceiling,
/// and an unverified channel's ceiling (empty) refuses it.
#[tokio::test]
async fn the_tools_are_authorized_like_every_builtin_including_the_unverified_ceiling() {
    let t = world().await;
    // A second, UNVERIFIED channel instance.
    sqlx::query("INSERT INTO channel_manifest (type, image, credential_mode, verification, features) VALUES ('unverified-type', $1, 'brokered', 'none', '{}'::jsonb)")
        .bind(format!("registry.example/u@sha256:{}", "0".repeat(64))).execute(&t.pool).await.unwrap();
    sqlx::query("INSERT INTO channel_instance (id, type, config) VALUES ('chan-u', 'unverified-type', '{}'::jsonb)").execute(&t.pool).await.unwrap();
    let conv_u = load_or_create_conversation(&t.pool, "chan-u", "c1")
        .await
        .unwrap();
    for chan in ["chan-1", "chan-u"] {
        grant_both(&t.pool, &t.alice, chan, "tool:kubeclaw/list_tasks").await;
    }
    make(&t, t.alice, "c1", "visible", None).await;
    let run = |chan: &'static str, conv: ConversationId| {
        let pool = t.pool.clone();
        let alice = t.alice;
        async move {
            let llm = Arc::new(FakeLlm::scripted(vec![
                tool_call("c1", "kubeclaw/list_tasks", json!({})),
                done(),
            ]));
            let mut deps = rich_deps(
                pool.clone(),
                llm.clone(),
                Arc::new(FakeCapability::new(vec![], HashMap::new())),
                Arc::new(RecordingSink::default()),
            );
            deps.builtins = vec![Arc::new(ListTasksBuiltin::new(pool.clone()))];
            let ctx = TurnContext {
                started_via: None,
                kind: kubeclaw_coordinator::turn::TurnKind::Inbound,
                native_identity: None,
                native_message_id: None,
                origin: Default::default(),
                conversation: conv,
                principal: alice,
                channel_instance: chan.into(),
                conversation_ref: "c1".into(),
                turn_id: kubeclaw_coordinator::TurnId(uuid::Uuid::new_v4().to_string()),
            };
            run_turn(&deps, ctx, Some("list".into()), Vec::new())
                .await
                .unwrap();
            result_text(&llm.requests()[1], "c1")
        }
    };
    let verified: Value =
        serde_json::from_str(&run("chan-1", t.conv).await).expect("the tool ran and returned JSON");
    assert_eq!(
        verified["tasks"].as_array().unwrap().len(),
        1,
        "positive control: on the verified channel the grant works"
    );
    let refused = run("chan-u", conv_u).await;
    assert_eq!(
        refused,
        format!(
            "kubeclaw/list_tasks is not offered on this turn: {}",
            kubeclaw_coordinator::turn::tools::BUILTIN_NOT_PERMITTED
        ),
        "the unverified ceiling hides the tool, and the reason names no grant"
    );
}

/// Through a real `run_turn` the model sees MCP-shaped text for BOTH outcomes of cancel_task: the JSON result
/// of a cancel, and the one `NO_SUCH_TASK` text for an id it does not own (a raw `Ok(Value)` would be `null`).
#[tokio::test]
async fn cancel_task_results_and_refusals_reach_the_model_as_text_through_run_turn() {
    let t = world().await;
    grant_both(&t.pool, &t.alice, "chan-1", "tool:kubeclaw/cancel_task").await;
    let mine = make(&t, t.alice, "c1", "mine", None).await;
    let bobs = make(&t, t.bob, "c1", "bobs", None).await;
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call("k1", "kubeclaw/cancel_task", json!({"task_id": mine.id.0})),
        tool_call("k2", "kubeclaw/cancel_task", json!({"task_id": bobs.id.0})),
        done(),
    ]));
    let mut deps = rich_deps(
        t.pool.clone(),
        llm.clone(),
        Arc::new(FakeCapability::new(vec![], HashMap::new())),
        Arc::new(RecordingSink::default()),
    );
    deps.builtins = vec![Arc::new(CancelTaskBuiltin::new(t.pool.clone()))];
    run_turn(
        &deps,
        ctx_for(t.alice, "c1", t.conv),
        Some("cancel".into()),
        Vec::new(),
    )
    .await
    .unwrap();
    let reqs = llm.requests();
    let ok: Value =
        serde_json::from_str(&result_text(&reqs[1], "k1")).expect("JSON text, not null");
    assert_eq!(
        (ok["status"].clone(), ok["already_finished"].clone()),
        (json!("cancelled"), json!(false))
    );
    assert!(result_text(&reqs[2], "k2").contains(NO_SUCH_TASK));
    assert_eq!(
        task::get_task(&t.pool, bobs.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        TaskStatus::Running
    );
}

/// What the model is offered for `ctx`, from the real `visible_tool_list` (both task tools registered).
async fn visible_names(pool: &PgPool, ctx: &TurnContext) -> Vec<String> {
    let policy = SqlPolicyEngine::new(pool.clone());
    let builtins: Vec<Arc<dyn BuiltinTool>> = vec![
        Arc::new(ListTasksBuiltin::new(pool.clone())),
        Arc::new(CancelTaskBuiltin::new(pool.clone())),
    ];
    let none = FakeCapability::new(vec![], HashMap::new());
    let mut names: Vec<String> = visible_tool_list(
        pool,
        &policy,
        ctx,
        &builtins,
        &none,
        None,
        std::time::Duration::from_secs(60),
        &kubeclaw_coordinator::capability::health::CapabilityHealth::disabled(),
    )
    .await
    .unwrap()
    .into_iter()
    .map(|t| t.name)
    .collect();
    names.sort();
    names
}

/// Mirrors G2's gating tests (schedule_lifecycle.rs): each task tool is invisible and refused without the grant,
/// a grant on only the user or only the channel is not enough, and an unverified channel is refused until the
/// ceiling is widened (positive controls throughout).
#[tokio::test]
async fn both_task_tools_are_gated_by_user_and_channel_grants_and_the_unverified_ceiling() {
    let t = world().await;
    let policy = SqlPolicyEngine::new(t.pool.clone());
    let carol = insert_user(&t.pool, "carol").await;
    let ctx_alice = turn_ctx(&t.pool, t.alice, "chan-1", "c1").await;
    let ctx_carol = turn_ctx(&t.pool, carol, "chan-1", "c1").await;
    for tool in [LIST_TASKS_TOOL, CANCEL_TASK_TOOL] {
        assert!(
            !authorize_tool(&policy, &ctx_alice, tool, None).await.unwrap(),
            "{tool}: no grants"
        );
    }
    assert!(
        visible_names(&t.pool, &ctx_alice).await.is_empty(),
        "no grants, nothing visible"
    );
    for tool in [LIST_TASKS_TOOL, CANCEL_TASK_TOOL] {
        let resource = format!("tool:{tool}");
        // User-only: carol holds the user grant, the channel does not.
        grant_role(&t.pool, "user", &carol.0.to_string(), "invoke", &resource).await;
        assert!(
            !authorize_tool(&policy, &ctx_carol, tool, None).await.unwrap(),
            "{tool}: user-only is not enough"
        );
        assert!(!visible_names(&t.pool, &ctx_carol)
            .await
            .contains(&tool.to_string()));
        // Channel-only: the channel grant arrives, alice has no user grant.
        grant_role(&t.pool, "channel_instance", "chan-1", "invoke", &resource).await;
        assert!(
            !authorize_tool(&policy, &ctx_alice, tool, None).await.unwrap(),
            "{tool}: channel-only is not enough"
        );
        assert!(!visible_names(&t.pool, &ctx_alice)
            .await
            .contains(&tool.to_string()));
        // Positive control: user AND channel.
        assert!(
            authorize_tool(&policy, &ctx_carol, tool, None).await.unwrap(),
            "{tool}: both grants allow"
        );
        assert!(visible_names(&t.pool, &ctx_carol)
            .await
            .contains(&tool.to_string()));
    }
    // Dispatch-time: a refused cancel_task never runs, whatever the model asks for (the ungranted alice).
    let running = make(&t, t.alice, "c1", "gated", None).await;
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call("g1", CANCEL_TASK_TOOL, json!({"task_id": running.id.0})),
        done(),
    ]));
    let mut deps = rich_deps(
        t.pool.clone(),
        llm.clone(),
        Arc::new(FakeCapability::new(vec![], HashMap::new())),
        Arc::new(RecordingSink::default()),
    );
    deps.builtins = vec![Arc::new(CancelTaskBuiltin::new(t.pool.clone()))];
    run_turn(
        &deps,
        ctx_for(t.alice, "c1", t.conv),
        Some("cancel".into()),
        Vec::new(),
    )
    .await
    .unwrap();
    assert!(result_text(&llm.requests()[1], "g1").contains(&format!(
        "{CANCEL_TASK_TOOL} is not offered on this turn: {}",
        kubeclaw_coordinator::turn::tools::BUILTIN_NOT_PERMITTED
    )));
    assert_eq!(
        task::get_task(&t.pool, running.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        TaskStatus::Running
    );
    // Alice finally holds both grants for both tools: allowed (positive control for the dispatch above).
    for tool in [LIST_TASKS_TOOL, CANCEL_TASK_TOOL] {
        grant_role(
            &t.pool,
            "user",
            &t.alice.0.to_string(),
            "invoke",
            &format!("tool:{tool}"),
        )
        .await;
        assert!(authorize_tool(&policy, &ctx_alice, tool, None).await.unwrap());
    }

    // Unverified channel: granted on both sides, still refused until the ceiling is widened per tool.
    sqlx::query("INSERT INTO channel_manifest (type, image, credential_mode, verification, features) VALUES ('unverified-type', $1, 'brokered', 'none', '{}'::jsonb)")
        .bind(format!("registry.example/u@sha256:{}", "0".repeat(64))).execute(&t.pool).await.unwrap();
    sqlx::query("INSERT INTO channel_instance (id, type, config) VALUES ('chan-u', 'unverified-type', '{}'::jsonb)").execute(&t.pool).await.unwrap();
    let ctx_u = turn_ctx(&t.pool, t.alice, "chan-u", "c1").await;
    for tool in [LIST_TASKS_TOOL, CANCEL_TASK_TOOL] {
        grant_both(&t.pool, &t.alice, "chan-u", &format!("tool:{tool}")).await;
    }
    assert!(
        visible_names(&t.pool, &ctx_u).await.is_empty(),
        "the unverified ceiling caps both tools"
    );
    for tool in [LIST_TASKS_TOOL, CANCEL_TASK_TOOL] {
        assert!(
            !authorize_tool(&policy, &ctx_u, tool, None).await.unwrap(),
            "{tool}: unverified"
        );
    }
    widen_unverified_ceiling(&t.pool, &format!("tool:{LIST_TASKS_TOOL}")).await;
    assert_eq!(
        visible_names(&t.pool, &ctx_u).await,
        vec![LIST_TASKS_TOOL.to_string()]
    );
    widen_unverified_ceiling(&t.pool, &format!("tool:{CANCEL_TASK_TOOL}")).await;
    assert_eq!(visible_names(&t.pool, &ctx_u).await.len(), 2);
    assert!(authorize_tool(&policy, &ctx_u, CANCEL_TASK_TOOL, None)
        .await
        .unwrap());
}

#[tokio::test]
async fn list_tasks_shows_progress_and_progress_at_for_running_and_finished_tasks() {
    let t = world().await;
    let running = make(&t, t.alice, "c1", "running", None).await;
    let done = make(&t, t.alice, "c1", "done", None).await;
    for ext in ["running", "done"] {
        match task::record_progress(
            &t.pool,
            "capability",
            "echo",
            ext,
            &format!("note of {ext}"),
        )
        .await
        .unwrap()
        {
            task::ProgressOutcome::Recorded(_) => {}
            other => panic!("{other:?}"),
        }
    }
    task::complete_task(
        &t.pool,
        "capability",
        "echo",
        "done",
        &json!([{"type":"text","text":"r"}]),
        false,
        task::ResultFiltered::None,
    )
    .await
    .unwrap();
    let list = ListTasksBuiltin::new(t.pool.clone());
    let v = list
        .call(&ctx_for(t.alice, "c1", t.conv), json!({}), META)
        .await
        .unwrap();
    let by_id = |id: &task::TaskId| {
        v["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["id"] == id.0.to_string())
            .unwrap()
            .clone()
    };
    for (id, ext) in [(&running.id, "running"), (&done.id, "done")] {
        let x = by_id(id);
        assert_eq!(x["progress"], format!("note of {ext}"), "{x}");
        assert!(x["progress_at"].as_str().is_some(), "{x}");
    }
    assert_eq!(
        by_id(&done.id)["status"],
        "completed",
        "a finished task keeps its last note"
    );
}

#[tokio::test]
async fn list_tasks_progress_is_null_for_a_job_task_and_for_a_task_with_no_note() {
    let t = world().await;
    make(&t, t.alice, "c1", "plain", None).await;
    let job_id = uuid::Uuid::new_v4();
    let ext = task::job_external_id(job_id);
    match task::create_task(
        &t.pool,
        &task::NewTask {
            scope_from: None,
            budget: None,
            max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
            chain_depth: 0,
            source: "job",
            id: Some(job_id),
            global_cap: Some(100),
            capability: "scan",
            external_id: &ext,
            principal: t.alice,
            channel_instance: "chan-1",
            conversation_ref: "c1",
            conversation_id: t.conv.0,
            origin_turn_id: "turn-1",
            description: "background tool scan",
            deadline_seconds: 3600,
            refuse: None,
            origin_tool: None,
            parent: None,
        },
    )
    .await
    .unwrap()
    {
        task::CreateOutcome::Created(_) => {}
        other => panic!("{other:?}"),
    }
    let list = ListTasksBuiltin::new(t.pool.clone());
    let v = list
        .call(&ctx_for(t.alice, "c1", t.conv), json!({}), META)
        .await
        .unwrap();
    assert_eq!(v["tasks"].as_array().unwrap().len(), 2);
    for x in v["tasks"].as_array().unwrap() {
        assert!(x["progress"].is_null() && x["progress_at"].is_null(), "{x}");
    }
}

#[tokio::test]
async fn list_tasks_does_not_show_another_conversations_progress() {
    let t = world().await;
    make(&t, t.alice, "c1", "mine", None).await;
    make(&t, t.alice, "c2", "elsewhere", None).await;
    match task::record_progress(&t.pool, "capability", "echo", "elsewhere", "SECRET NOTE")
        .await
        .unwrap()
    {
        task::ProgressOutcome::Recorded(_) => {}
        other => panic!("{other:?}"),
    }
    let list = ListTasksBuiltin::new(t.pool.clone());
    let v = list
        .call(&ctx_for(t.alice, "c1", t.conv), json!({}), META)
        .await
        .unwrap();
    assert!(!v.to_string().contains("SECRET NOTE"), "{v}");
    assert_eq!(v["tasks"].as_array().unwrap().len(), 1);
}
#[tokio::test]
async fn list_tasks_shows_a_job_tasks_progress_note_as_the_self_route_records_it() {
    let t = world().await;
    let job_id = uuid::Uuid::new_v4();
    let ext = task::job_external_id(job_id);
    match task::create_task(
        &t.pool,
        &task::NewTask {
            scope_from: None,
            budget: None,
            max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
            chain_depth: 0,
            source: "job", id: Some(job_id), global_cap: Some(100), capability: "scan", external_id: &ext, principal: t.alice,
            channel_instance: "chan-1", conversation_ref: "c1", conversation_id: t.conv.0, origin_turn_id: "turn-1",
            description: "background tool scan", deadline_seconds: 3600, refuse: None, origin_tool: None,
            parent: None,
        },
    )
    .await
    .unwrap()
    {
        task::CreateOutcome::Created(_) => {}
        other => panic!("{other:?}"),
    }
    // exactly the call `POST /v1/tasks/self/progress` makes (source "job", the tool name, the job's external id)
    match task::record_progress(&t.pool, "job", "scan", &ext, "scanned 3 of 12").await.unwrap() {
        task::ProgressOutcome::Recorded(_) => {}
        other => panic!("{other:?}"),
    }
    let v = ListTasksBuiltin::new(t.pool.clone()).call(&ctx_for(t.alice, "c1", t.conv), json!({}), META).await.unwrap();
    let x = v["tasks"].as_array().unwrap().iter().find(|x| x["id"] == job_id.to_string()).expect("the job is listed").clone();
    assert_eq!(x["progress"], "scanned 3 of 12", "{x}");
    assert!(x["progress_at"].as_str().is_some(), "{x}");
}

#[tokio::test]
async fn the_model_task_list_does_not_show_the_budget() {
    let t = world().await;
    let row = make(&t, t.alice, "c1", "budgeted", None).await;
    sqlx::query("UPDATE task SET budget_tokens = 1000, budget_cost_microusd = 5, spent_tokens = 3 WHERE id = $1")
        .bind(row.id.0)
        .execute(&t.pool)
        .await
        .unwrap();
    let v = ListTasksBuiltin::new(t.pool.clone()).call(&ctx_for(t.alice, "c1", t.conv), json!({}), META).await.unwrap();
    let item = v["tasks"][0].as_object().unwrap();
    assert_eq!(item["id"], row.id.0.to_string(), "positive control: the budgeted task is listed");
    let keys: Vec<&str> = item.keys().map(String::as_str).collect();
    assert!(!keys.iter().any(|k| k.contains("budget") || k.contains("spent")), "{keys:?}");
}

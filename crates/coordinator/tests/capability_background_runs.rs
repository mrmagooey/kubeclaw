//! Capability-started background agent runs (docs/specs/2026-12-22-v2-capability-background-runs.md), at the coordinator level.
//!
//! This file owns the shared harness (`W`, `world`, `child`, which starts a run through the real `start_background`); later tasks append tests and extend `W` (the HTTP state of the gateway
//! tests is one more field, built by its own constructor, so the tests here are untouched by it).

mod common;

use common::cbr_world::*;
use common::{grant_both, rich_deps, running_task, RecordingSink};
use kubeclaw_broker::{DelegationClaims, DelegationMode};
use kubeclaw_coordinator::config::BackgroundConfig;
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::task::background::BackgroundJobs;
use kubeclaw_coordinator::task::delivery::DeliveryOutcome;
use kubeclaw_coordinator::task::events::{deliver_pass, TaskEventDeps};
use kubeclaw_coordinator::task::tools::CancelTaskBuiltin;
use kubeclaw_coordinator::task::{agent_pass, task_tick_and_wait};
use kubeclaw_coordinator::turn::agent::capability_bg::{capability_run_id, BackgroundRunOutcome};
use kubeclaw_coordinator::turn::agent::launcher::{AgentLauncher, TurnAgentLauncher};
use kubeclaw_coordinator::turn::agent::profile_snapshot;
use kubeclaw_coordinator::turn::control::AgentRunLimits;
use kubeclaw_coordinator::turn::tools::{BuiltinTool, CallMeta};
use kubeclaw_coordinator::turn::TurnDeps;
use kubeclaw_coordinator::{FakeCapability, HttpMcpClient};
use kubeclaw_store::agent_profile::{self, AgentMode};
use kubeclaw_store::agent_run::{self, NewRun, RunStatus, StartedBy};
use kubeclaw_store::task::{self, TaskId};
use serde_json::json;
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

// ------------------------------------------------------------------------------------------------ Task 8: delivery, notices

#[tokio::test]
async fn completed_child_is_undeliverable_caller() {
    let w = world(vec!["REPORT: done"]).await;
    let id = child(&w, "scan").await;
    run_pending(&w).await;
    let status: String = sqlx::query_scalar("SELECT status FROM task WHERE id = $1")
        .bind(id)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        status, "completed",
        "the child ran to its end through its run"
    );

    let denies = count(
        &w.pool,
        "SELECT count(*) FROM authz_audit WHERE verdict = 'deny'",
    )
    .await;
    let model_calls = w.llm.requests().len();
    let outcomes = tokio::time::timeout(WAIT, task_tick_and_wait(&w.deps))
        .await
        .expect("a tick");
    assert_eq!(outcomes, vec![(TaskId(id), DeliveryOutcome::Caller)]);
    let (delivery, reason): (String, Option<String>) =
        sqlx::query_as("SELECT delivery_status, delivery_reason FROM task WHERE id = $1")
            .bind(id)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(
        (delivery.as_str(), reason.as_deref()),
        ("undeliverable", Some("caller"))
    );
    assert_eq!(
        count(
            &w.pool,
            "SELECT count(*) FROM authz_audit WHERE verdict = 'deny'"
        )
        .await,
        denies,
        "no deny audit row"
    );
    assert_eq!(
        count(&w.pool, "SELECT count(*) FROM hook_notice").await,
        0,
        "no notice"
    );
    assert!(
        w.sink.starts().is_empty() && w.sink.ends().is_empty(),
        "nothing was sent to the channel"
    );
    assert_eq!(
        w.llm.requests().len(),
        model_calls,
        "no follow-up turn started"
    );
}

#[tokio::test]
async fn parent_still_gets_exactly_one_followup() {
    // Reply 0 is the child's run, reply 1 the parent's follow-up turn.
    let w = world(vec!["REPORT: done", "all done"]).await;
    let id = child(&w, "scan").await;
    run_pending(&w).await;
    let done = task::complete_task(
        &w.pool,
        "capability",
        "echo",
        "parent-1",
        &json!([{"type": "text", "text": "parent result"}]),
        false,
        task::ResultFiltered::None,
    )
    .await
    .unwrap();
    assert!(
        matches!(done, task::CompleteOutcome::Completed(_)),
        "{done:?}"
    );

    let outcomes = tokio::time::timeout(WAIT, task_tick_and_wait(&w.deps))
        .await
        .expect("a tick");
    let of = |t: TaskId| {
        outcomes
            .iter()
            .filter(|(i, _)| *i == t)
            .map(|(_, o)| o.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(of(TaskId(id)), vec![DeliveryOutcome::Caller]);
    assert_eq!(
        of(w.parent.id),
        vec![DeliveryOutcome::Started],
        "{outcomes:?}"
    );
    assert_eq!(w.sink.starts().len(), 1, "exactly one follow-up turn");
    assert_eq!(
        w.llm.requests().len(),
        2,
        "the child's run and the parent's follow-up"
    );
    let delivery: String = sqlx::query_scalar("SELECT delivery_status FROM task WHERE id = $1")
        .bind(w.parent.id.0)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(delivery, "delivered");
}

#[tokio::test]
async fn queue_notice_skips_a_child() {
    use wiremock::matchers::body_partial_json;
    let w = world(vec!["REPORT: done"]).await;
    let id = child(&w, "scan").await;
    run_pending(&w).await;

    // A capability declaring the hook whose reply carries a notice, granted to alice.
    let server = wiremock::MockServer::start().await;
    for (method, body) in [
        ("notifications/initialized", None),
        (
            "initialize",
            Some(json!({"protocolVersion": "2025-06-18", "capabilities": {}})),
        ),
        (
            "tools/call",
            Some(
                json!({"content": [{"type": "text", "text": "ok"}], "isError": false, "_meta": {"kubeclaw/notice": "child done"}}),
            ),
        ),
    ] {
        let mock = wiremock::Mock::given(body_partial_json(json!({"method": method})));
        match body {
            None => {
                mock.respond_with(wiremock::ResponseTemplate::new(202))
                    .mount(&server)
                    .await
            }
            Some(result) => mock.respond_with(EchoId(result)).mount(&server).await,
        }
    }
    sqlx::query(
        "INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks) VALUES ('notifier', $1, $2, '{}'::text[], ARRAY['kubeclaw.on_task_complete'])",
    )
    .bind(format!("registry.example/notifier@sha256:{}", "0".repeat(64)))
    .bind(server.uri())
    .execute(&w.pool)
    .await
    .unwrap();
    grant_both(&w.pool, &w.alice, "chan-1", "capability:notifier").await;
    // The outbox never gets a row for a child; write one by hand, as a belt check.
    sqlx::query(
        "INSERT INTO task_event_outbox (event_id, task_id, principal, capability, status, occurred_at) \
         SELECT gen_random_uuid(), t.id, t.principal, 'notifier', t.status, t.ended_at FROM task t WHERE t.id = $1",
    )
    .bind(id)
    .execute(&w.pool)
    .await
    .unwrap();

    let deps = TaskEventDeps {
        pool: w.pool.clone(),
        client: Arc::new(HttpMcpClient::new(Duration::from_secs(5))),
        keyring: Arc::new(kubeclaw_broker::KeyRing::generate("k1")),
        policy: Arc::new(kubeclaw_policy::SqlPolicyEngine::new(w.pool.clone())),
        identity_token_max_bytes: 4096,
    };
    let report = deliver_pass(&deps).await.unwrap();
    assert_eq!(
        report.delivered, 1,
        "the hook call itself still happened: {report:?}"
    );
    assert_eq!(
        count(&w.pool, "SELECT count(*) FROM hook_notice").await,
        0,
        "but no notice was queued for the child"
    );
}

// ------------------------------------------------------------------------------------------------ Task 9: the start

async fn parent_nested_calls(w: &W) -> i32 {
    task::get_task(&w.pool, w.parent.id)
        .await
        .unwrap()
        .unwrap()
        .nested_calls
}

#[tokio::test]
async fn start_creates_task_run_and_audit() {
    let w = world(vec![]).await;
    let before = parent_nested_calls(&w).await;
    let run = started(start(&w, request(&w, "scan")).await);
    let id = run.run.row.id;

    let t = task::get_task(&w.pool, TaskId(id)).await.unwrap().unwrap();
    assert_eq!(
        (t.source.as_str(), t.parent_task_id),
        ("agent", Some(w.parent.id.0))
    );
    assert_eq!(t.external_id, task::agent_external_id(id));
    assert_eq!(
        (
            t.channel_instance.as_str(),
            t.conversation_ref.as_str(),
            t.origin_turn_id.as_str()
        ),
        (
            w.parent.channel_instance.as_str(),
            w.parent.conversation_ref.as_str(),
            w.parent.origin_turn_id.as_str()
        )
    );
    assert_eq!(t.conversation_id, Some(w.conv.0));

    let r = agent_run::get(&w.pool, id).await.unwrap().unwrap();
    assert_eq!(
        (
            r.started_by.as_str(),
            r.started_via.as_deref(),
            r.mode.as_str(),
            r.approval_reachable,
            r.status.as_str()
        ),
        (
            "capability",
            Some("capability:echo"),
            "background",
            false,
            "pending"
        )
    );
    assert_eq!(r.task_id, Some(id));
    assert_eq!(r.task_text, "scan");
    assert_eq!(r.parent_turn_id, w.parent.origin_turn_id);

    let rows: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT resource, verdict, via FROM authz_audit WHERE principal = $1 AND verb = 'invoke' ORDER BY id",
    )
    .bind(w.alice.0)
    .fetch_all(&w.pool)
    .await
    .unwrap();
    for resource in ["tool:kubeclaw/run_agent", "agent:general"] {
        assert!(
            rows.contains(&(
                resource.into(),
                "allow".into(),
                Some("capability:echo".into())
            )),
            "{resource}: {rows:?}"
        );
    }
    assert!(
        rows.contains(&(
            format!("task:{id}"),
            "allow".into(),
            Some("agent:general".into())
        )),
        "the task creation is audited with the task's own source label: {rows:?}"
    );
    tokio::time::timeout(Duration::from_secs(2), w.deps.background.wake_notified())
        .await
        .expect("the agent pass was woken");
    assert_eq!(parent_nested_calls(&w).await, before + 1);
}

#[tokio::test]
async fn denied_profile_is_audited_and_spends_nothing() {
    let w = world(vec![]).await;
    let before = parent_nested_calls(&w).await;
    let mut req = request(&w, "scan");
    req.profile = "other".into();
    let outcome = start(&w, req).await;
    assert!(
        matches!(
            &outcome,
            BackgroundRunOutcome::NotAvailable { audited: true, .. }
        ),
        "{outcome:?}"
    );
    let denies: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT resource, via FROM authz_audit WHERE principal = $1 AND verdict = 'deny'",
    )
    .bind(w.alice.0)
    .fetch_all(&w.pool)
    .await
    .unwrap();
    assert_eq!(
        denies,
        vec![("agent:other".into(), Some("capability:echo".into()))]
    );
    assert_eq!(
        (agent_tasks(&w.pool).await, run_rows(&w.pool).await),
        (0, 0)
    );
    assert_eq!(parent_nested_calls(&w).await, before, "no budget spent");
    // The twin: the granted profile starts.
    started(start(&w, request(&w, "scan")).await);
}

#[tokio::test]
async fn idempotent_replay_returns_same_run() {
    let w = world(vec![]).await;
    let before = parent_nested_calls(&w).await;
    let mut req = request(&w, "scan");
    req.idempotency_key = Some("k".into());
    let first = started(start(&w, req.clone()).await);
    let BackgroundRunOutcome::Replayed(again) = start(&w, req.clone()).await else {
        panic!("the second start with the key must replay");
    };
    assert_eq!(first.run.row.id, again.run.row.id);
    assert_eq!(
        first.run.row.id,
        capability_run_id("echo", w.alice.0, w.parent.id.0, "k", "general")
    );
    assert_eq!(
        (agent_tasks(&w.pool).await, run_rows(&w.pool).await),
        (1, 1)
    );
    assert_eq!(
        parent_nested_calls(&w).await,
        before + 1,
        "the replay spent no budget"
    );
}

#[tokio::test]
async fn different_key_principal_task_profile_give_different_runs() {
    let w = world(vec![]).await;
    let mut special = general();
    special.name = "special".into();
    agent_profile::put(&w.pool, &special).await.unwrap();
    grant_both(&w.pool, &w.alice, "chan-1", "agent:special").await;
    let parent2 = running_task(&w.pool, w.alice, "c1", "parent-2").await;

    let keyed = |key: &str| {
        let mut r = request(&w, "scan");
        r.idempotency_key = Some(key.into());
        r
    };
    let mut other_profile = keyed("k");
    other_profile.profile = "special".into();
    let mut other_parent = keyed("k");
    other_parent.parent_task = parent2.id;
    let mut ids = std::collections::HashSet::new();
    for req in [keyed("k"), keyed("k2"), other_profile, other_parent] {
        ids.insert(started(start(&w, req).await).run.row.id);
    }
    assert_eq!(ids.len(), 4, "four distinct runs");
    assert_eq!(agent_tasks(&w.pool).await, 4);
}

#[tokio::test]
async fn burned_key_is_key_used() {
    let w = world(vec![]).await;
    let mut req = request(&w, "scan");
    req.idempotency_key = Some("k".into());
    let id = started(start(&w, req.clone()).await).run.row.id;
    sqlx::query("DELETE FROM agent_run WHERE id = $1")
        .bind(id)
        .execute(&w.pool)
        .await
        .unwrap();
    let outcome = start(&w, req).await;
    assert!(
        matches!(outcome, BackgroundRunOutcome::KeyUsed),
        "{outcome:?}"
    );
    let (status, by): (String, Option<String>) =
        sqlx::query_as("SELECT status, cancelled_by FROM task WHERE id = $1")
            .bind(id)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(
        (status.as_str(), by.as_deref()),
        ("cancelled", Some("capability:echo")),
        "the orphan task of the burned key is cancelled, labelled with the capability"
    );
}

#[tokio::test]
async fn refused_start_does_not_burn_the_key() {
    let limits = AgentRunLimits {
        max_per_task: 1,
        ..AgentRunLimits::default()
    };
    let w = world_with(vec![], Some(limits)).await;
    let first = started(start(&w, request(&w, "one")).await).run.row.id;
    let mut req = request(&w, "two");
    req.idempotency_key = Some("k".into());
    let outcome = start(&w, req.clone()).await;
    assert!(
        matches!(outcome, BackgroundRunOutcome::TooManyRuns),
        "{outcome:?}"
    );
    assert_eq!(
        agent_tasks(&w.pool).await,
        1,
        "the refusal wrote no task row"
    );
    task::cancel_task_system(&w.pool, TaskId(first), "test")
        .await
        .unwrap();
    started(start(&w, req).await);
}

#[tokio::test]
async fn concurrent_same_key_starts_yield_one_run() {
    let w = world(vec![]).await;
    let mut req = request(&w, "scan");
    req.idempotency_key = Some("k".into());
    let handles: Vec<_> = (0..8)
        .map(|_| {
            let launcher = w.launcher.clone();
            let req = req.clone();
            tokio::spawn(async move { launcher.start_background(req).await })
        })
        .collect();
    let mut started_n = 0;
    for h in handles {
        match tokio::time::timeout(WAIT, h)
            .await
            .expect("no hang")
            .unwrap()
        {
            BackgroundRunOutcome::Started(_) => started_n += 1,
            BackgroundRunOutcome::Replayed(_) | BackgroundRunOutcome::RequestInProgress => {}
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(started_n, 1);
    assert_eq!(
        (agent_tasks(&w.pool).await, run_rows(&w.pool).await),
        (1, 1)
    );
}

#[tokio::test]
async fn start_lock_timeout_maps() {
    let w = world(vec![]).await;
    let kind = agent_run::StartLockKind::Capability;
    let held = agent_run::lock_start(
        &w.pool,
        &w.launcher.start_gate(),
        kind,
        w.alice.0,
        Duration::from_secs(1),
    )
    .await
    .unwrap()
    .expect("the lock is free");
    let outcome = start(&w, request(&w, "scan")).await;
    assert!(
        matches!(outcome, BackgroundRunOutcome::RequestInProgress),
        "{outcome:?}"
    );
    held.unlock().await;
    started(start(&w, request(&w, "scan")).await);

    // Every start slot of the process is taken by another user's start.
    let w = world(vec![]).await;
    let launcher = Arc::new(
        TurnAgentLauncher::new(w.deps.clone())
            .with_start_permits(1)
            .with_start_wait(START_WAIT),
    );
    let bob = common::insert_user(&w.pool, "bob").await;
    let held = agent_run::lock_start(
        &w.pool,
        &launcher.start_gate(),
        kind,
        bob.0,
        Duration::from_secs(1),
    )
    .await
    .unwrap()
    .expect("the gate is free");
    let outcome = launcher.start_background(request(&w, "scan")).await;
    assert!(
        matches!(outcome, BackgroundRunOutcome::StartBusy),
        "{outcome:?}"
    );
    held.unlock().await;
}

#[tokio::test]
async fn limits_and_caps() {
    // Per-task cap.
    let limits = AgentRunLimits {
        max_per_task: 1,
        ..AgentRunLimits::default()
    };
    let w = world_with(vec![], Some(limits)).await;
    started(start(&w, request(&w, "one")).await);
    let outcome = start(&w, request(&w, "two")).await;
    assert!(
        matches!(outcome, BackgroundRunOutcome::TooManyRuns),
        "{outcome:?}"
    );

    // The parent's nested-call budget: refused, and the count unchanged.
    let w = world(vec![]).await;
    sqlx::query("UPDATE task SET nested_calls = 100 WHERE id = $1")
        .bind(w.parent.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let outcome = start(&w, request(&w, "scan")).await;
    assert!(
        matches!(outcome, BackgroundRunOutcome::TaskBudget),
        "{outcome:?}"
    );
    assert_eq!(
        (parent_nested_calls(&w).await, agent_tasks(&w.pool).await),
        (100, 0)
    );

    // The user's 20 running tasks.
    let w = world(vec![]).await;
    for i in 0..20 {
        running_task(&w.pool, w.alice, "c1", &format!("filler-{i}")).await;
    }
    let BackgroundRunOutcome::Capacity(text) = start(&w, request(&w, "scan")).await else {
        panic!("expected Capacity");
    };
    assert_eq!(text, "too many running background tasks (limit 20)");

    // The global background cap.
    let limits = AgentRunLimits {
        max_background: 1,
        ..AgentRunLimits::default()
    };
    let w = world_with(vec![], Some(limits)).await;
    started(start(&w, request(&w, "one")).await);
    let BackgroundRunOutcome::Capacity(text) = start(&w, request(&w, "two")).await else {
        panic!("expected Capacity");
    };
    assert_eq!(text, "too many subagents are running; try later");

    // The parent's deadline: under 30 s left is refused; a longer request is clamped to the parent's.
    let w = world(vec![]).await;
    sqlx::query("UPDATE task SET deadline_at = now() + interval '20 seconds' WHERE id = $1")
        .bind(w.parent.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let outcome = start(&w, request(&w, "scan")).await;
    assert!(
        matches!(outcome, BackgroundRunOutcome::DeadlineTooClose),
        "{outcome:?}"
    );
    sqlx::query("UPDATE task SET deadline_at = now() + interval '90 seconds' WHERE id = $1")
        .bind(w.parent.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let mut req = request(&w, "scan");
    req.deadline_seconds = Some(86_400);
    let id = started(start(&w, req).await).run.row.id;
    let parent = task::get_task(&w.pool, w.parent.id).await.unwrap().unwrap();
    let child = task::get_task(&w.pool, TaskId(id)).await.unwrap().unwrap();
    assert!(
        child.deadline_at <= parent.deadline_at,
        "{} > {}",
        child.deadline_at,
        parent.deadline_at
    );
}

async fn tokens(w: &W, kind: &str) -> f64 {
    sqlx::query_scalar("SELECT tokens::float8 FROM quota_bucket WHERE kind = $1")
        .bind(kind)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn quota_refusal_keeps_the_token() {
    // agent_run exhausted: refused, task_create untouched, nothing written.
    let w = world(vec![]).await;
    bucket(&w, "agent_run", 0).await;
    bucket(&w, "task_create", 5).await;
    let outcome = start(&w, request(&w, "scan")).await;
    let BackgroundRunOutcome::Quota(text) = outcome else {
        panic!("{outcome:?}")
    };
    assert!(text.contains("quota exceeded for agent_run"), "{text}");
    assert_eq!(tokens(&w, "task_create").await, 5.0);
    assert_eq!(agent_tasks(&w.pool).await, 0);

    // task_create exhausted: refused, and the agent_run token stays spent.
    let w = world(vec![]).await;
    bucket(&w, "agent_run", 5).await;
    bucket(&w, "task_create", 0).await;
    let outcome = start(&w, request(&w, "scan")).await;
    let BackgroundRunOutcome::Quota(text) = outcome else {
        panic!("{outcome:?}")
    };
    assert!(text.contains("quota exceeded for task_create"), "{text}");
    assert_eq!(tokens(&w, "agent_run").await, 4.0);
    assert_eq!(agent_tasks(&w.pool).await, 0);
}

#[tokio::test]
async fn ceiling_narrows_stored_effective_tools() {
    let w = world(vec![]).await;
    let open = started(start(&w, request(&w, "one")).await);
    assert!(
        open.run.row.effective_tools.to_string().contains("plain"),
        "{}",
        open.run.row.effective_tools
    );
    let mut req = request(&w, "two");
    req.ceiling = Some(vec!["other_tool".into()]);
    let narrowed = started(start(&w, req).await);
    assert!(
        !narrowed
            .run
            .row
            .effective_tools
            .to_string()
            .contains("plain"),
        "{}",
        narrowed.run.row.effective_tools
    );
}

#[tokio::test]
async fn attachments_resolve_in_the_parents_conversation() {
    let w = world(vec![]).await;
    grant_both(&w.pool, &w.alice, "chan-1", "tool:kubeclaw/read_attachment").await;
    let sha = "a".repeat(64);
    let png: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0];
    kubeclaw_store::attachment::insert_blob(
        &w.pool,
        "chan-1",
        &sha,
        "image/png",
        png.len() as i64,
        png,
    )
    .await
    .unwrap();
    let blocks = json!([{"type": "kubeclaw_attachment", "sha256": sha, "mime": "image/png", "size": png.len(), "name": "pic.png"}]);
    kubeclaw_store::conversation::append_user_message_with_attachments(
        &w.pool,
        w.conv,
        &blocks,
        "chan-1",
        &[sha],
        None,
    )
    .await
    .unwrap();
    let mut req = request(&w, "look");
    req.attachments = vec!["att_aaaaaaaaaaaa".into()];
    let run = started(start(&w, req).await);
    assert_eq!(
        run.run.row.attachments.as_array().map(Vec::len),
        Some(1),
        "{}",
        run.run.row.attachments
    );

    let mut unknown = request(&w, "look");
    unknown.attachments = vec!["att_bbbbbbbbbbbb".into()];
    let outcome = start(&w, unknown).await;
    assert!(
        matches!(
            &outcome,
            BackgroundRunOutcome::NotAvailable { audited: false, .. }
        ),
        "{outcome:?}"
    );
    assert_eq!(agent_tasks(&w.pool).await, 1);
}

#[tokio::test]
async fn parent_gone_between_read_and_create() {
    let w = world(vec![]).await;
    // Hold the parent's row: the start reads it (a plain read), then waits for the lock in the create transaction.
    let mut tx = w.pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM task WHERE id = $1 FOR UPDATE")
        .bind(w.parent.id.0)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    let launcher = w.launcher.clone();
    let req = request(&w, "scan");
    let racing = tokio::spawn(async move { launcher.start_background(req).await });
    tokio::time::sleep(Duration::from_millis(400)).await;
    sqlx::query("UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'test' WHERE id = $1")
        .bind(w.parent.id.0)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let outcome = tokio::time::timeout(WAIT, racing)
        .await
        .expect("no hang")
        .unwrap();
    assert!(
        matches!(outcome, BackgroundRunOutcome::ParentNotRunning),
        "{outcome:?}"
    );
    assert_eq!(
        (agent_tasks(&w.pool).await, run_rows(&w.pool).await),
        (0, 0),
        "no orphan"
    );
}

#[tokio::test]
async fn insert_failure_leaves_no_task() {
    let w = world(vec![]).await;
    let mut req = request(&w, "scan");
    req.idempotency_key = Some("k".into());
    let run_id = capability_run_id("echo", w.alice.0, w.parent.id.0, "k", "general");
    // An `agent_run` row (a running foreground one: a pending row needs a task) with the run's id: the start's own insert then fails on the primary key.
    let profile = general();
    let squatter = NewRun {
        id: Some(run_id),
        profile: profile.name.clone(),
        mode: "foreground".into(),
        principal: w.alice.0,
        conversation_id: w.conv.0,
        channel_instance_id: "chan-1".into(),
        conversation_ref: "c1".into(),
        parent_turn_id: "turn-0".into(),
        parent_tool_use_id: String::new(),
        task_id: None,
        status: RunStatus::Running,
        profile_snapshot: profile_snapshot(&profile),
        effective_tools: json!([]),
        model: None,
        task_text: "squat".into(),
        chain_depth: 0,
        attachments: vec![],
        started_by: StartedBy::Capability,
        started_via: Some("capability:echo".into()),
        approval_reachable: false,
        run_depth: 0,
        parent_run_id: None,
        api_key: None,
    };
    agent_run::insert(
        &w.pool,
        &squatter,
        w.deps.background.instance_id(),
        w.deps.background.agent_lease(),
        None,
    )
    .await
    .unwrap();
    let outcome = start(&w, req).await;
    assert!(
        matches!(outcome, BackgroundRunOutcome::Internal),
        "{outcome:?}"
    );
    // One transaction: the failed run insert took the task row with it, the parent's nested-call unit is not spent and the key is free.
    assert_eq!(
        count(
            &w.pool,
            &format!("SELECT count(*) FROM task WHERE id = '{run_id}'")
        )
        .await,
        0,
        "no task row survives a failed run insert"
    );
    assert_eq!(parent_nested_calls(&w).await, 0);
}

#[tokio::test]
async fn parent_of_another_user_or_without_conversation_is_not_running() {
    let w = world(vec![]).await;
    let before = parent_nested_calls(&w).await;
    bucket(&w, "agent_run", 5).await;
    bucket(&w, "task_create", 5).await;

    // Another user against alice's parent: refused, nothing written or spent.
    let bob = common::insert_user(&w.pool, "bob").await;
    let mut req = request(&w, "scan");
    req.principal = bob;
    let outcome = start(&w, req).await;
    assert!(
        matches!(outcome, BackgroundRunOutcome::ParentNotRunning),
        "{outcome:?}"
    );

    // A parent whose conversation is gone (NULL): refused.
    sqlx::query("UPDATE task SET conversation_id = NULL WHERE id = $1")
        .bind(w.parent.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let outcome = start(&w, request(&w, "scan")).await;
    assert!(
        matches!(outcome, BackgroundRunOutcome::ParentNotRunning),
        "{outcome:?}"
    );

    assert_eq!(
        (agent_tasks(&w.pool).await, run_rows(&w.pool).await),
        (0, 0)
    );
    assert_eq!(parent_nested_calls(&w).await, before);
    assert_eq!(
        (
            tokens(&w, "agent_run").await,
            tokens(&w, "task_create").await
        ),
        (5.0, 5.0)
    );
}

// ------------------------------------------------------------------------------------------------ Task 10: the gateway start route

#[tokio::test]
async fn bg_start_happy_path_202() {
    let (w, h) = http_world().await;
    let (status, v) = h.start(&w, None).await;
    assert_eq!(status, 202, "{v}");
    let id: Uuid = v["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(
        (
            v["kind"].as_str(),
            v["status"].as_str(),
            v["terminal"].as_bool()
        ),
        (Some("agent_run"), Some("pending"), Some(false))
    );
    // The gateway view names the user by id only: a capability learns a username through `identity_claims`, never from a run view.
    assert_eq!(v["user"], json!({"id": w.alice.0}), "{v}");
    let (status, _, got) = get_run(&w, &h, &run_path(id)).await;
    assert_eq!(status, 200, "{got}");
    assert_eq!(got["user"], json!({"id": w.alice.0}), "{got}");
    let (status, _, list) = call(&h, "GET", "/v1/agent-runs", &h.token(&w), None).await;
    assert_eq!(status, 200, "{list}");
    assert_eq!(list["items"][0]["user"], json!({"id": w.alice.0}), "{list}");
    assert_eq!(
        v["parent_task"],
        json!({"id": w.parent.id.0, "external_id": "parent-1"})
    );
    assert_eq!(v["started_via"], "capability:echo");
    assert_eq!(v["profile"], "general");
    assert!(v["result"].is_null() && v["result_source"].is_null(), "{v}");
    assert!(
        v["api_key"].is_null()
            && v["ended_at"].is_null()
            && v["created_at"].is_string()
            && v["deadline_at"].is_string(),
        "{v}"
    );
    assert_eq!(v["approvals"], false);
    for key in kubeclaw_coordinator::admin::run_view::COMMON_KEYS
        .iter()
        .chain(kubeclaw_coordinator::admin::run_view::AGENT_KEYS)
    {
        assert!(v.get(key).is_some(), "missing {key}: {v}");
    }
    // The rows exist and are linked.
    let (parent, source): (Option<Uuid>, String) =
        sqlx::query_as("SELECT parent_task_id, source FROM task WHERE id = $1")
            .bind(id)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!((parent, source.as_str()), (Some(w.parent.id.0), "agent"));
    assert_eq!(run_rows(&w.pool).await, 1);
    let (by, via): (String, Option<String>) =
        sqlx::query_as("SELECT started_by, started_via FROM agent_run WHERE id = $1")
            .bind(id)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(
        (by.as_str(), via.as_deref()),
        ("capability", Some("capability:echo"))
    );
}

#[tokio::test]
async fn turn_token_with_background_is_wrong_kind_with_text() {
    let (w, h) = http_world().await;
    let token = turn_token(&w, &h, "capability:echo", None).await;
    let (status, v) = h.post(&token, None, &bg_body()).await;
    assert_eq!(status, 403, "{v}");
    assert_eq!(
        v["error"]["message"],
        "wrong_kind: background runs need a task delegation"
    );
    assert_eq!(
        denies(&w).await,
        vec![("agent-runs".to_string(), "wrong_kind".to_string())]
    );
    assert_eq!(
        (agent_tasks(&w.pool).await, run_rows(&w.pool).await),
        (0, 0)
    );
}

#[tokio::test]
async fn task_token_without_background_is_wrong_kind() {
    let (w, h) = http_world().await;
    for body in [
        json!({"profile": "general", "task": "scan"}),
        json!({"profile": "general", "task": "scan", "background": false}),
    ] {
        let (status, v) = h.post(&h.token(&w), None, &body).await;
        assert_eq!((status, code(&v).as_str()), (403, "wrong_kind"), "{v}");
    }
    assert_eq!(
        denies(&w)
            .await
            .iter()
            .filter(|d| d.1 == "wrong_kind")
            .count(),
        2,
        "every wrong_kind refusal is audited"
    );
    assert_eq!(
        (agent_tasks(&w.pool).await, run_rows(&w.pool).await),
        (0, 0)
    );
    // The twin: with `background: true` the same token starts a run.
    assert_eq!(h.start(&w, None).await.0, 202);
}

#[tokio::test]
async fn service_token_and_tool_via_refused() {
    let (w, h) = http_world().await;
    let svc: Uuid = sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = 'svc:echo'"#)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    let service = DelegationClaims {
        tree: None,
        cid: None,
        agent_run: None,
        guard_hops: None,
        sub: svc.to_string(),
        via: "capability:echo".into(),
        mode: DelegationMode::Service,
        turn_id: None,
        channel_instance: None,
        conversation_ref: None,
        depth: 1,
        epoch: Some(0),
        task_id: None,
        scope: kubeclaw_broker::ScopeClaim::Unscoped,
    };
    let token = h
        .ring
        .mint_delegation(&service, Duration::from_secs(120))
        .unwrap();
    let (status, v) = h.post(&token, None, &bg_body()).await;
    assert_eq!(
        (status, code(&v).as_str()),
        (403, "wrong_kind"),
        "service: {v}"
    );
    let token = turn_token(&w, &h, "tool:plain", None).await;
    let (status, v) = h.post(&token, None, &bg_body()).await;
    assert_eq!(
        (status, code(&v).as_str()),
        (403, "wrong_kind"),
        "tool via: {v}"
    );
    assert_eq!(
        (agent_tasks(&w.pool).await, run_rows(&w.pool).await),
        (0, 0)
    );
}

#[tokio::test]
async fn token_claiming_agent_task_is_bad_token() {
    let (w, h) = http_world().await;
    let child = child(&w, "scan").await;
    let row = task::get_task(&w.pool, TaskId(child))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.source, "agent");
    // The child's own row-consistent `via`, so only the `source = 'agent'` rule can refuse it.
    let via = kubeclaw_store::task::via_label(&row.source, &row.capability);
    let claims = DelegationClaims {
        tree: None,
        cid: None,
        agent_run: None,
        guard_hops: None,
        sub: w.alice.0.to_string(),
        via,
        mode: DelegationMode::Task,
        turn_id: None,
        channel_instance: Some(row.channel_instance.clone()),
        conversation_ref: Some(row.conversation_ref.clone()),
        depth: 1,
        epoch: Some(0),
        task_id: Some(child.to_string()),
        scope: kubeclaw_broker::ScopeClaim::Unscoped,
    };
    let token = h
        .ring
        .mint_delegation(&claims, Duration::from_secs(120))
        .unwrap();
    let before = agent_tasks(&w.pool).await;
    let (status, v) = h.post(&token, None, &bg_body()).await;
    assert_eq!((status, code(&v).as_str()), (401, "invalid_token"), "{v}");
    assert_eq!(agent_tasks(&w.pool).await, before, "no grandchild");
}

#[tokio::test]
async fn agent_run_claim_refused() {
    let (w, h) = http_world().await;
    // A Task token cannot carry an agent_run claim at all (shape-guarded at mint).
    let mut claims = DelegationClaims {
        tree: None,
        cid: None,
        agent_run: Some(Uuid::new_v4().to_string()),
        guard_hops: None,
        sub: w.alice.0.to_string(),
        via: "capability:echo".into(),
        mode: DelegationMode::Task,
        turn_id: None,
        channel_instance: Some("chan-1".into()),
        conversation_ref: Some("c1".into()),
        depth: 1,
        epoch: Some(0),
        task_id: Some(w.parent.id.0.to_string()),
        scope: kubeclaw_broker::ScopeClaim::Unscoped,
    };
    assert!(h
        .ring
        .mint_delegation(&claims, Duration::from_secs(60))
        .is_err());
    claims.agent_run = None;
    assert!(h
        .ring
        .mint_delegation(&claims, Duration::from_secs(60))
        .is_ok());
    // A token minted inside a run (Turn mode) is no background starter.
    let token = turn_token(&w, &h, "capability:echo", Some(Uuid::new_v4())).await;
    let (status, v) = h.post(&token, None, &bg_body()).await;
    assert_eq!((status, code(&v).as_str()), (403, "wrong_kind"), "{v}");
    assert_eq!(
        (agent_tasks(&w.pool).await, run_rows(&w.pool).await),
        (0, 0)
    );
}

#[tokio::test]
async fn not_declared_without_entry() {
    let (w, h) = http_world().await;
    set_uses(&w, json!({"tasks": true, "agents": ["other"]})).await;
    let (status, v) = h.start(&w, None).await;
    assert_eq!((status, code(&v).as_str()), (403, "not_declared"), "{v}");
    set_uses(&w, json!({"tasks": true})).await;
    let (status, v) = h.start(&w, None).await;
    assert_eq!((status, code(&v).as_str()), (403, "not_declared"), "{v}");
    assert!(denies(&w)
        .await
        .iter()
        .any(|d| d == &("agent:general".to_string(), "not_declared".to_string())));
    assert_eq!(
        (agent_tasks(&w.pool).await, run_rows(&w.pool).await),
        (0, 0)
    );
    // The twin: declared, it starts.
    set_uses(&w, json!({"tasks": true, "agents": ["general"]})).await;
    assert_eq!(h.start(&w, None).await.0, 202);
}

#[tokio::test]
async fn missing_run_agent_grant_denied_and_audited_once() {
    let (w, h) = http_world().await;
    revoke(&w, "user", "tool:kubeclaw/run_agent").await;
    let (status, v) = h.start(&w, None).await;
    assert_eq!(
        (status, v["error"]["type"].as_str()),
        (403, Some("permission_error")),
        "{v}"
    );
    let rows: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT resource, verdict, via FROM authz_audit WHERE principal = $1 AND verdict = 'deny'",
    )
    .bind(w.alice.0)
    .fetch_all(&w.pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        vec![(
            "tool:kubeclaw/run_agent".to_string(),
            "deny".to_string(),
            Some("capability:echo".to_string())
        )],
        "one row, from the policy check"
    );
    assert_eq!(
        (agent_tasks(&w.pool).await, run_rows(&w.pool).await),
        (0, 0)
    );
    assert_eq!(parent_nested_calls(&w).await, 0, "nothing spent");
}

#[tokio::test]
async fn missing_agent_profile_grant() {
    let (w, h) = http_world().await;
    revoke(&w, "user", "agent:general").await;
    let (status, v) = h.start(&w, None).await;
    assert_eq!(
        (status, v["error"]["type"].as_str()),
        (403, Some("permission_error")),
        "{v}"
    );
    assert!(
        denies(&w).await.iter().any(|d| d.0 == "agent:general"),
        "{:?}",
        denies(&w).await
    );
    assert_eq!(
        (agent_tasks(&w.pool).await, run_rows(&w.pool).await),
        (0, 0)
    );
}

#[tokio::test]
async fn channel_ceiling_denies() {
    let (w, h) = http_world().await;
    revoke(&w, "channel_instance", "agent:general").await;
    let (status, v) = h.start(&w, None).await;
    assert_eq!(
        (status, v["error"]["type"].as_str()),
        (403, Some("permission_error")),
        "{v}"
    );
    assert_eq!(
        (agent_tasks(&w.pool).await, run_rows(&w.pool).await),
        (0, 0)
    );
}

#[tokio::test]
async fn attachments_need_uses_attachments() {
    let (w, h) = http_world().await;
    let body = json!({"profile": "general", "task": "scan", "background": true, "attachments": ["att_0123456789ab"]});
    let (status, v) = h.post(&h.token(&w), None, &body).await;
    assert_eq!((status, code(&v).as_str()), (403, "not_declared"), "{v}");
    // The twin: with `uses.attachments` the request gets past the manifest check (the unknown handle is the launcher's refusal).
    set_uses(
        &w,
        json!({"tasks": true, "agents": ["general"], "attachments": true}),
    )
    .await;
    let (status, v) = h.post(&h.token(&w), None, &body).await;
    assert_eq!(status, 403, "{v}");
    assert_ne!(code(&v), "not_declared", "{v}");
    assert_eq!(
        (agent_tasks(&w.pool).await, run_rows(&w.pool).await),
        (0, 0)
    );
}

#[tokio::test]
async fn quota_refusals_403() {
    let (w, h) = http_world().await;
    bucket(&w, "agent_run", 0).await;
    bucket(&w, "task_create", 5).await;
    let (status, v) = h.start(&w, None).await;
    assert_eq!(
        (status, v["error"]["type"].as_str()),
        (403, Some("permission_error")),
        "{v}"
    );
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("quota exceeded for agent_run"),
        "{v}"
    );
    let (w, h) = http_world().await;
    bucket(&w, "agent_run", 5).await;
    bucket(&w, "task_create", 0).await;
    let (status, v) = h.start(&w, None).await;
    assert_eq!(status, 403, "{v}");
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("quota exceeded for task_create"),
        "{v}"
    );
    assert_eq!(
        tokens(&w, "agent_run").await,
        4.0,
        "the agent_run token stays spent"
    );
    assert_eq!(
        (agent_tasks(&w.pool).await, run_rows(&w.pool).await),
        (0, 0)
    );
    assert!(
        denies(&w)
            .await
            .contains(&("agent:general".to_string(), "not_permitted".to_string())),
        "the quota refusal is audited"
    );
}

#[tokio::test]
async fn profile_unavailable_403() {
    let (w, h) = http_world().await;
    let mut p = general();
    p.name = "fgonly".into();
    p.modes = AgentMode::Foreground;
    agent_profile::put(&w.pool, &p).await.unwrap();
    set_uses(&w, json!({"tasks": true, "agents": ["general", "fgonly"]})).await;
    for resource in ["agent:fgonly"] {
        common::grant_both(&w.pool, &w.alice, "chan-1", resource).await;
    }
    let body = json!({"profile": "fgonly", "task": "scan", "background": true});
    let (status, v) = h.post(&h.token(&w), None, &body).await;
    assert_eq!(
        (status, v["error"]["type"].as_str()),
        (403, Some("permission_error")),
        "{v}"
    );
    assert_eq!(
        (agent_tasks(&w.pool).await, run_rows(&w.pool).await),
        (0, 0)
    );
    // The twin: a profile that allows background starts.
    assert_eq!(h.start(&w, None).await.0, 202);
}

#[tokio::test]
async fn launcher_unwired_503() {
    let w = world(vec![]).await;
    let h = serve(&w, |s| s, false).await;
    let (status, v) = h.start(&w, None).await;
    assert_eq!(
        (status, code(&v).as_str()),
        (503, "agent_runs_unavailable"),
        "{v}"
    );
    assert_eq!(
        denies(&w)
            .await
            .iter()
            .filter(|d| d.0 == "agent:general")
            .count(),
        1,
        "audited"
    );
    assert_eq!(
        (agent_tasks(&w.pool).await, run_rows(&w.pool).await),
        (0, 0)
    );
}

#[tokio::test]
async fn idempotent_replay_200_same_run() {
    let (w, h) = http_world().await;
    let (first, a) = h.start(&w, Some("key-1")).await;
    let (second, b) = h.start(&w, Some("key-1")).await;
    assert_eq!((first, second), (202, 200), "{a} {b}");
    assert_eq!(a["id"], b["id"]);
    assert_eq!(agent_tasks(&w.pool).await, 1);
    assert_eq!(run_rows(&w.pool).await, 1);
    let (third, c) = h.start(&w, Some("key-2")).await;
    assert_eq!(third, 202);
    assert_ne!(a["id"], c["id"], "another key is another run");
    // A malformed key is a 400 (audited), and starts nothing.
    for bad in ["two words", &"k".repeat(129)] {
        let (status, v) = h.start(&w, Some(bad)).await;
        assert_eq!(
            (status, code(&v).as_str()),
            (400, "invalid_request_error"),
            "{v}"
        );
    }
    assert_eq!(agent_tasks(&w.pool).await, 2);
    assert!(denies(&w)
        .await
        .iter()
        .any(|d| d.1 == "invalid_request_error"));
}

#[tokio::test]
async fn replay_of_a_completed_run_returns_its_result() {
    let w = world(vec!["REPORT: all done"]).await;
    let h = serve(&w, |s| s, true).await;
    let (first, a) = h.start(&w, Some("done-key")).await;
    assert_eq!(first, 202, "{a}");
    run_pending(&w).await;
    // The worker restarts after the run ended and replays its key: the answer is the full view, as a GET would give.
    let (second, b) = h.start(&w, Some("done-key")).await;
    assert_eq!(second, 200, "{b}");
    assert_eq!(b["id"], a["id"]);
    assert_eq!(b["terminal"], true, "{b}");
    assert_eq!(b["result_source"], "task", "{b}");
    assert!(b["result"].as_str().unwrap().contains("all done"), "{b}");
}

#[tokio::test]
async fn burned_key_409() {
    let (w, h) = http_world().await;
    let (_, a) = h.start(&w, Some("k")).await;
    sqlx::query("DELETE FROM agent_run WHERE id = $1")
        .bind(a["id"].as_str().unwrap().parse::<Uuid>().unwrap())
        .execute(&w.pool)
        .await
        .unwrap();
    let (status, v) = h.start(&w, Some("k")).await;
    assert_eq!(
        (status, code(&v).as_str()),
        (409, "idempotency_key_used"),
        "{v}"
    );
    assert_eq!(h.start(&w, Some("k2")).await.0, 202, "a new key starts");
}

#[tokio::test]
async fn refused_start_with_key_then_retry_succeeds() {
    let (w, h) = http_world().await;
    sqlx::query("UPDATE task SET deadline_at = now() + interval '20 seconds' WHERE id = $1")
        .bind(w.parent.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let (status, v) = h.start(&w, Some("retry")).await;
    assert_eq!(
        (status, code(&v).as_str()),
        (409, "task_deadline_too_close"),
        "{v}"
    );
    assert_eq!(
        (agent_tasks(&w.pool).await, run_rows(&w.pool).await),
        (0, 0),
        "a refused start writes no task row"
    );
    sqlx::query("UPDATE task SET deadline_at = now() + interval '1 hour' WHERE id = $1")
        .bind(w.parent.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let (status, v) = h.start(&w, Some("retry")).await;
    assert_eq!(
        status, 202,
        "the retry with the same key is not burned: {v}"
    );
    // The same for the per-task cap.
    let limits = AgentRunLimits {
        max_per_task: 1,
        ..AgentRunLimits::default()
    };
    let w = world_with(vec![], Some(limits)).await;
    let h = serve(&w, |s| s, true).await;
    assert_eq!(h.start(&w, Some("one")).await.0, 202);
    let (status, v) = h.start(&w, Some("two")).await;
    assert_eq!((status, code(&v).as_str()), (429, "too_many_runs"), "{v}");
    let running: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM task WHERE parent_task_id = $1")
        .bind(w.parent.id.0)
        .fetch_all(&w.pool)
        .await
        .unwrap();
    for id in running {
        task::cancel_task_labelled(
            &w.pool,
            TaskId(id),
            w.alice,
            "capability:echo",
            "capability:echo",
        )
        .await
        .unwrap();
    }
    assert_eq!(
        h.start(&w, Some("two")).await.0,
        202,
        "the refused key was not burned"
    );
}

#[tokio::test]
async fn a_background_start_spends_against_the_member_cap() {
    let (w, h) = http_world().await;
    sqlx::query(r#"UPDATE capability_manifest SET uses = uses || '{"nested_calls_per_task": 2}'::jsonb WHERE name = 'echo'"#)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(h.start(&w, Some("one")).await.0, 202);
    assert_eq!(h.start(&w, Some("two")).await.0, 202);
    assert_eq!(parent_nested_calls(&w).await, 2);
    let runs = agent_tasks(&w.pool).await;
    let (status, v) = h.start(&w, Some("three")).await;
    assert_eq!(
        (status, code(&v).as_str()),
        (429, "task_budget_exceeded"),
        "{v}"
    );
    assert_eq!(
        parent_nested_calls(&w).await,
        2,
        "a refused start spends nothing"
    );
    assert_eq!(agent_tasks(&w.pool).await, runs, "and creates no run");
}

#[tokio::test]
async fn too_many_runs_429_budget_429_nothing_spent() {
    let limits = AgentRunLimits {
        max_per_task: 1,
        ..AgentRunLimits::default()
    };
    let w = world_with(vec![], Some(limits)).await;
    let h = serve(&w, |s| s, true).await;
    assert_eq!(h.start(&w, None).await.0, 202);
    let spent = parent_nested_calls(&w).await;
    assert_eq!(spent, 1, "a start spends one unit, inside the transaction");
    let (status, v) = h.start(&w, None).await;
    assert_eq!(
        (status, code(&v).as_str(), v["error"]["type"].as_str()),
        (429, "too_many_runs", Some("rate_limit_error")),
        "{v}"
    );
    assert_eq!(
        parent_nested_calls(&w).await,
        spent,
        "a refused start spends nothing"
    );
    // The budget: used up (the gateway config's 100).
    let (w, h) = http_world().await;
    sqlx::query("UPDATE task SET nested_calls = 100 WHERE id = $1")
        .bind(w.parent.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let (status, v) = h.start(&w, None).await;
    assert_eq!(
        (status, code(&v).as_str()),
        (429, "task_budget_exceeded"),
        "{v}"
    );
    assert_eq!(
        (parent_nested_calls(&w).await, agent_tasks(&w.pool).await),
        (100, 0)
    );
}

#[tokio::test]
async fn deadline_floor_409() {
    let (w, h) = http_world().await;
    sqlx::query("UPDATE task SET deadline_at = now() + interval '29 seconds' WHERE id = $1")
        .bind(w.parent.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let (status, v) = h.start(&w, None).await;
    assert_eq!(
        (status, code(&v).as_str()),
        (409, "task_deadline_too_close"),
        "{v}"
    );
    assert_eq!(
        (agent_tasks(&w.pool).await, parent_nested_calls(&w).await),
        (0, 0)
    );
    sqlx::query("UPDATE task SET deadline_at = now() + interval '90 seconds' WHERE id = $1")
        .bind(w.parent.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let body = json!({"profile": "general", "task": "scan", "background": true, "deadline_seconds": 86400});
    let (status, v) = h.post(&h.token(&w), None, &body).await;
    assert_eq!(status, 202, "{v}");
    let deadline: chrono::DateTime<chrono::Utc> =
        v["deadline_at"].as_str().unwrap().parse().unwrap();
    let parent = task::get_task(&w.pool, w.parent.id).await.unwrap().unwrap();
    assert!(
        deadline <= parent.deadline_at,
        "the child's deadline never exceeds the parent's"
    );
}

#[tokio::test]
async fn hostile_bodies_leave_no_task_row() {
    let w = world(vec![]).await;
    let h = serve(
        &w,
        |s| s.with_body_read_timeout(Duration::from_millis(300)),
        true,
    )
    .await;
    let token = h.token(&w);
    let b = |extra: serde_json::Value| {
        let mut v = bg_body();
        v.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        v.to_string()
    };
    let cases: Vec<(&str, u16, String)> = vec![
        ("NUL in task", 400, b(json!({"task": "a\u{0}b"}))),
        (
            "task of 16001 characters",
            400,
            b(json!({"task": "x".repeat(16_001)})),
        ),
        ("empty task", 400, b(json!({"task": ""}))),
        (
            "background as a string",
            400,
            b(json!({"background": "true"})),
        ),
        ("background as a number", 400, b(json!({"background": 1}))),
        ("deadline 29", 400, b(json!({"deadline_seconds": 29}))),
        (
            "deadline 86401",
            400,
            b(json!({"deadline_seconds": 86_401})),
        ),
        (
            "deadline as a string",
            400,
            b(json!({"deadline_seconds": "60"})),
        ),
        ("unknown key", 400, b(json!({"approvals": true}))),
        ("identity in the body", 400, b(json!({"sub": "x"}))),
        (
            "duplicate key",
            400,
            r#"{"profile":"general","task":"a","task":"b","background":true}"#.to_string(),
        ),
        ("not json", 400, "nope".to_string()),
        (
            "body over 64 KiB",
            413,
            format!(
                "{{\"profile\":\"general\",\"task\":\"scan\",\"background\":true,\"pad\":\"{}\"}}",
                "x".repeat(65_537)
            ),
        ),
    ];
    for (label, expected, body) in cases {
        let (status, v) = h.post_raw(&token, Some("hostile"), body).await;
        assert_eq!(status, expected, "{label}: {v}");
        assert_eq!(
            (agent_tasks(&w.pool).await, run_rows(&w.pool).await),
            (0, 0),
            "{label}: no task row"
        );
    }
    // A client that stalls mid-body: 408.
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut tcp = tokio::net::TcpStream::connect(h.base.trim_start_matches("http://"))
        .await
        .unwrap();
    let head = format!(
        "POST /v1/agent-runs HTTP/1.1\r\nHost: x\r\nx-kubeclaw-delegation: {token}\r\nidempotency-key: hostile\r\ncontent-type: application/json\r\ncontent-length: 100\r\n\r\n{{"
    );
    tcp.write_all(head.as_bytes()).await.unwrap();
    let mut buf = vec![0u8; 4096];
    let n = tokio::time::timeout(Duration::from_secs(10), tcp.read(&mut buf))
        .await
        .expect("the stalled body is refused")
        .unwrap();
    assert!(
        String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 408"),
        "{}",
        String::from_utf8_lossy(&buf[..n])
    );
    assert_eq!(
        (
            agent_tasks(&w.pool).await,
            run_rows(&w.pool).await,
            parent_nested_calls(&w).await
        ),
        (0, 0, 0)
    );
    // The key is unburned, and the boundaries are accepted: 16000 characters, deadlines 30 and 86400.
    let (status, v) = h
        .post_raw(
            &token,
            Some("hostile"),
            b(json!({"task": "x".repeat(16_000), "deadline_seconds": 30})),
        )
        .await;
    assert_eq!(status, 202, "{v}");
    let (status, v) = h
        .post_raw(&token, None, b(json!({"deadline_seconds": 86_400})))
        .await;
    assert_eq!(status, 202, "{v}");
    // A body of exactly 64 KiB passes the cap.
    let base = bg_body().to_string();
    let padded = format!("{base}{}", " ".repeat(65_536 - base.len()));
    assert_eq!(padded.len(), 65_536);
    let (status, v) = h.post_raw(&token, None, padded).await;
    assert_eq!(status, 202, "{v}");
}

#[tokio::test]
async fn task_mode_start_uses_other_pool_not_agent_run_pool() {
    let w = world(vec![]).await;
    // An agent-run pool with no room at all: Turn requests are refused, a Task start does not need it.
    let h = serve(&w, |s| s.with_agent_run_permits(0, 0), true).await;
    let token = turn_token(&w, &h, "capability:echo", None).await;
    let (status, v) = h
        .post(&token, None, &json!({"profile": "general", "task": "go"}))
        .await;
    assert_eq!(
        (status, code(&v).as_str()),
        (429, "concurrency_cap"),
        "positive control: {v}"
    );
    let (status, v) = h.start(&w, None).await;
    assert_eq!(status, 202, "{v}");
}

// ------------------------------------------------------------------------------------------------ Task 11: read, wait, list, cancel

#[tokio::test]
async fn get_returns_view_without_wait() {
    let (w, h) = http_world().await;
    let id = child(&w, "scan").await;
    let (status, headers, v) = get_run(&w, &h, &run_path(id)).await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(headers["cache-control"], "no-store");
    assert_eq!(v["id"], json!(id));
    assert_eq!(
        (v["status"].as_str(), v["terminal"].as_bool()),
        (Some("pending"), Some(false))
    );
    assert_eq!(
        v["parent_task"],
        json!({"id": w.parent.id.0, "external_id": "parent-1"})
    );
    assert_eq!(v["started_via"], "capability:echo");
    assert!(v["result"].is_null() && v["result_source"].is_null(), "{v}");
    for key in kubeclaw_coordinator::admin::run_view::COMMON_KEYS
        .iter()
        .chain(kubeclaw_coordinator::admin::run_view::AGENT_KEYS)
    {
        assert!(v.get(key).is_some(), "missing {key}: {v}");
    }
}

#[tokio::test]
async fn get_terminal_has_result_source_task() {
    let w = world(vec!["REPORT: all done"]).await;
    let h = serve(&w, |s| s, true).await;
    let id = child(&w, "scan").await;
    run_pending(&w).await;
    let (status, _, v) = get_run(&w, &h, &run_path(id)).await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(
        (v["status"].as_str(), v["terminal"].as_bool()),
        (Some("completed"), Some(true))
    );
    assert_eq!(v["result_source"], "task", "{v}");
    assert!(v["result"].as_str().unwrap().contains("all done"), "{v}");
}

#[tokio::test]
async fn get_pruned_result_source_after_retention() {
    let w = world(vec!["REPORT: all done"]).await;
    let h = serve(&w, |s| s, true).await;
    let id = child(&w, "scan").await;
    run_pending(&w).await;
    sqlx::query("UPDATE task SET result_content = NULL, result_pruned_at = now() WHERE id = $1")
        .bind(id)
        .execute(&w.pool)
        .await
        .unwrap();
    let (status, _, v) = get_run(&w, &h, &run_path(id)).await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["result_source"], "pruned", "{v}");
    assert!(v["result"].is_null(), "{v}");
}

#[tokio::test]
async fn get_wait_returns_on_terminal() {
    let w = world(vec!["REPORT: all done"]).await;
    let h = serve(&w, |s| s, true).await;
    let id = child(&w, "scan").await;
    let open = spawn_get(&h, h.token(&w), format!("{}?wait=10", run_path(id)));
    wait_waiters(&h, 1).await;
    run_pending(&w).await;
    let ((status, _, v), took) = open.await.unwrap();
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["status"], "completed", "{v}");
    assert!(took < Duration::from_secs(6), "returned early: {took:?}");
    assert_eq!(h.state.agent_run_waiters_open(), 0);
}

#[tokio::test]
async fn get_wait_times_out_at_the_bound_with_non_terminal_view() {
    // Real time: a paused clock would also fast-forward the database and socket timeouts of the in-process server.
    let (w, h) = http_world().await;
    let id = child(&w, "scan").await;
    let started = std::time::Instant::now();
    let (status, _, v) = get_run(&w, &h, &format!("{}?wait=2", run_path(id))).await;
    let took = started.elapsed();
    assert_eq!(status, 200, "{v}");
    assert_eq!(
        (v["status"].as_str(), v["terminal"].as_bool()),
        (Some("pending"), Some(false))
    );
    assert!(
        took >= Duration::from_millis(1900) && took < Duration::from_secs(8),
        "{took:?}"
    );
    assert_eq!(h.state.agent_run_waiters_open(), 0);
}

#[tokio::test]
async fn wait_permit_exhaustion_429_concurrency_cap() {
    let w = world(vec![]).await;
    let h = serve(&w, |s| s.with_agent_run_waiters(1, 1), true).await;
    let id = child(&w, "scan").await;
    let path = format!("{}?wait=3", run_path(id));
    let baseline = denies(&w).await;
    let first = spawn_get(&h, h.token(&w), path.clone());
    wait_waiters(&h, 1).await;
    let (status, headers, v) = get_run(&w, &h, &path).await;
    assert_eq!((status, code(&v).as_str()), (429, "concurrency_cap"), "{v}");
    assert_eq!(headers["retry-after"], "1");
    assert_eq!(
        denies(&w).await,
        baseline,
        "a permit refusal is not audited"
    );
    let ((status, _, _), _) = first.await.unwrap();
    assert_eq!(status, 200);
    assert_eq!(h.state.agent_run_waiters_open(), 0);
    let (status, _, v) = get_run(&w, &h, &format!("{}?wait=1", run_path(id))).await;
    assert_eq!(status, 200, "the permit was released: {v}");
}

#[tokio::test]
async fn wait_survives_the_parent_ending() {
    let w = world(vec![]).await;
    let h = serve(&w, |s| s, true).await;
    let id = child(&w, "scan").await;
    let open = spawn_get(&h, h.token(&w), format!("{}?wait=10", run_path(id)));
    tokio::time::sleep(Duration::from_millis(500)).await;
    task::admin_cancel_task(&w.pool, w.parent.id, w.alice)
        .await
        .unwrap();
    // The run row turns terminal only when the agent loop ends the pending run of the cancelled child task.
    run_pending(&w).await;
    let ((status, _, v), _) = open.await.unwrap();
    assert_eq!(status, 200, "{v}");
    assert_eq!(
        (v["status"].as_str(), v["terminal"].as_bool()),
        (Some("cancelled"), Some(true)),
        "{v}"
    );
    assert_eq!(h.state.agent_run_waiters_open(), 0);
    let (status, _, v) = get_run(&w, &h, &run_path(id)).await;
    assert_eq!((status, code(&v).as_str()), (401, "task_ended"), "{v}");
}

#[tokio::test]
async fn bad_id_and_bad_wait_are_400() {
    let (w, h) = http_world().await;
    let id = child(&w, "scan").await;
    let (status, _, v) = get_run(&w, &h, "/v1/agent-runs/not-a-uuid").await;
    assert_eq!(
        (status, code(&v).as_str()),
        (400, "invalid_request_error"),
        "{v}"
    );
    for wait in ["26", "-1", "1.5", "", "1&wait=2", "+1", "0x1", "1&other=1"] {
        let (status, _, v) = get_run(&w, &h, &format!("{}?wait={wait}", run_path(id))).await;
        assert_eq!(
            (status, code(&v).as_str()),
            (400, "invalid_request_error"),
            "wait={wait:?}: {v}"
        );
    }
    for ok in ["0", "00"] {
        let started = std::time::Instant::now();
        let url = format!("{}?wait={ok}", run_path(id));
        let (status, _, v) = get_run(&w, &h, &url).await;
        assert_eq!(status, 200, "wait={ok}: {v}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}

#[tokio::test]
async fn foreign_runs_are_404_with_one_text() {
    let w = world(vec![]).await;
    let h = serve(&w, |s| s, true).await;
    let mine = child(&w, "mine").await;
    // Another task's run of the same user.
    let other_parent = common::running_task(&w.pool, w.alice, "c1", "parent-2").await;
    let mut req = request(&w, "theirs");
    req.parent_task = other_parent.id;
    let BackgroundRunOutcome::Started(theirs) = start(&w, req).await else {
        panic!("the second task's child did not start")
    };
    // Another user's run under this very task.
    let bob = common::insert_user(&w.pool, "bob").await;
    let bobs = child(&w, "bobs").await;
    sqlx::query("UPDATE agent_run SET principal = $2 WHERE id = $1")
        .bind(bobs)
        .bind(bob.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let baseline = denies(&w).await;
    let mut bodies = vec![];
    for id in [theirs.run.row.id, bobs, Uuid::new_v4()] {
        let (status, _, v) = get_run(&w, &h, &run_path(id)).await;
        assert_eq!(status, 404, "{v}");
        assert_eq!(v["error"]["type"], "not_found_error");
        bodies.push(v);
        let (status, _, v) = call(
            &h,
            "POST",
            &format!("{}/cancel", run_path(id)),
            &h.token(&w),
            None,
        )
        .await;
        assert_eq!(status, 404, "{v}");
        bodies.push(v);
    }
    assert!(
        bodies.windows(2).all(|p| p[0] == p[1]),
        "one text: {bodies:?}"
    );
    assert_eq!(
        denies(&w).await,
        baseline,
        "an ownership miss writes no audit row"
    );
    assert_eq!(
        get_run(&w, &h, &run_path(mine)).await.0,
        200,
        "positive control"
    );
}

#[tokio::test]
async fn list_filters_and_keyset() {
    let w = world(vec!["one", "two"]).await;
    let h = serve(&w, |s| s, true).await;
    let (a, b, c) = (
        child(&w, "a").await,
        child(&w, "b").await,
        child(&w, "c").await,
    );
    let (status, _, v) = call(
        &h,
        "POST",
        &format!("{}/cancel", run_path(b)),
        &h.token(&w),
        None,
    )
    .await;
    assert_eq!(status, 202, "{v}");
    run_pending(&w).await;
    let ids = |v: &serde_json::Value| -> Vec<String> {
        v["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["id"].as_str().unwrap().to_string())
            .collect()
    };
    let (status, _, v) = get_run(&w, &h, "/v1/agent-runs").await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(ids(&v), [c, b, a].map(|i| i.to_string()), "newest first");
    assert!(v["next_cursor"].is_null());
    for item in v["items"].as_array().unwrap() {
        assert!(
            item.get("result").is_none() && item.get("result_source").is_none(),
            "{item}"
        );
        assert_eq!(item["started_via"], "capability:echo");
    }
    let (_, _, v) = get_run(&w, &h, "/v1/agent-runs?status=cancelled").await;
    assert_eq!(ids(&v), [b.to_string()]);
    let (_, _, v) = get_run(&w, &h, "/v1/agent-runs?status=completed").await;
    assert_eq!(ids(&v).len(), 2);
    // Keyset walk, two per page.
    let (_, _, p1) = get_run(&w, &h, "/v1/agent-runs?limit=2").await;
    assert_eq!(ids(&p1), [c, b].map(|i| i.to_string()));
    let cursor = p1["next_cursor"].as_str().expect("more pages").to_string();
    let (_, _, p2) = get_run(&w, &h, &format!("/v1/agent-runs?limit=2&cursor={cursor}")).await;
    assert_eq!(ids(&p2), [a.to_string()]);
    assert!(p2["next_cursor"].is_null());
    for bad in [
        "status=nope",
        "limit=0",
        "limit=501",
        "limit=x",
        "cursor=!!",
        "other=1",
        "limit=1&limit=2",
    ] {
        let (status, _, v) = get_run(&w, &h, &format!("/v1/agent-runs?{bad}")).await;
        assert_eq!(
            (status, code(&v).as_str()),
            (400, "invalid_request_error"),
            "{bad}: {v}"
        );
    }
}

async fn task_state(w: &W, id: Uuid) -> (String, Option<String>) {
    sqlx::query_as("SELECT status, cancelled_by FROM task WHERE id = $1")
        .bind(id)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn cancel_running_202_audited_cancelled_by_capability() {
    let w = world(vec![]).await;
    let h = serve(&w, |s| s, true).await;
    let id = child(&w, "scan").await;
    let (status, _, v) = call(
        &h,
        "POST",
        &format!("{}/cancel", run_path(id)),
        &h.token(&w),
        Some("{\"ignored\":true}"),
    )
    .await;
    assert_eq!(status, 202, "{v}");
    assert_eq!(v["id"], json!(id));
    assert_eq!(
        task_state(&w, id).await,
        ("cancelled".to_string(), Some("capability:echo".to_string()))
    );
    let audit: (String, String, Option<String>) = sqlx::query_as(
        "SELECT verdict, resource, via FROM authz_audit WHERE resource = $1 AND reason = 'task cancelled by capability'",
    )
    .bind(format!("task:{id}"))
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(
        audit,
        (
            "allow".into(),
            format!("task:{id}"),
            Some("capability:echo".into())
        )
    );
    // The run's own status settles once the agent loop ends the pending run of the cancelled task.
    run_pending(&w).await;
    let (_, _, v) = get_run(&w, &h, &run_path(id)).await;
    assert_eq!(v["status"], "cancelled", "{v}");
    assert_eq!(v["terminal"], true);
}

#[tokio::test]
async fn cancel_pending_run_is_ended_by_the_pass() {
    let w = world(vec![]).await;
    let h = serve(&w, |s| s, true).await;
    let id = child(&w, "scan").await;
    let run_status = |w: &W| {
        let pool = w.pool.clone();
        async move {
            sqlx::query_scalar::<_, String>("SELECT status FROM agent_run WHERE id = $1")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    assert_eq!(
        call(
            &h,
            "POST",
            &format!("{}/cancel", run_path(id)),
            &h.token(&w),
            None
        )
        .await
        .0,
        202
    );
    assert_eq!(run_status(&w).await, "pending", "nothing ended the run yet");
    let (ended, _) = agent_run::finish_pending_of_ended_tasks_detailed(&w.pool)
        .await
        .unwrap();
    assert_eq!(ended.len(), 1);
    assert_eq!(run_status(&w).await, "cancelled");
}

#[tokio::test]
async fn cancel_twice_200_idempotent() {
    let w = world(vec![]).await;
    let h = serve(&w, |s| s, true).await;
    let id = child(&w, "scan").await;
    let path = format!("{}/cancel", run_path(id));
    assert_eq!(call(&h, "POST", &path, &h.token(&w), None).await.0, 202);
    run_pending(&w).await;
    let (status, _, again) = call(&h, "POST", &path, &h.token(&w), None).await;
    assert_eq!(status, 200, "{again}");
    assert_eq!(again["status"], "cancelled");
    let rows: i64 = count(
        &w.pool,
        "SELECT count(*) FROM authz_audit WHERE reason = 'task cancelled by capability'",
    )
    .await;
    assert_eq!(rows, 1, "the second cancel wrote nothing");
}

#[tokio::test]
async fn cancel_foreign_404() {
    let w = world(vec![]).await;
    let h = serve(&w, |s| s, true).await;
    let other_parent = common::running_task(&w.pool, w.alice, "c1", "parent-2").await;
    let mut req = request(&w, "theirs");
    req.parent_task = other_parent.id;
    let BackgroundRunOutcome::Started(theirs) = start(&w, req).await else {
        panic!("no child")
    };
    let id = theirs.run.row.id;
    let (status, _, v) = call(
        &h,
        "POST",
        &format!("{}/cancel", run_path(id)),
        &h.token(&w),
        None,
    )
    .await;
    assert_eq!(status, 404, "{v}");
    assert_eq!(
        task_state(&w, id).await.0,
        "running",
        "the foreign run was not touched"
    );
}

#[tokio::test]
async fn read_routes_refuse_turn_and_service_tokens() {
    let (w, h) = http_world().await;
    let id = child(&w, "scan").await;
    let svc: Uuid = sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = 'svc:echo'"#)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    let service = DelegationClaims {
        tree: None,
        cid: None,
        agent_run: None,
        guard_hops: None,
        sub: svc.to_string(),
        via: "capability:echo".into(),
        mode: DelegationMode::Service,
        turn_id: None,
        channel_instance: None,
        conversation_ref: None,
        depth: 1,
        epoch: Some(0),
        task_id: None,
        scope: kubeclaw_broker::ScopeClaim::Unscoped,
    };
    let tokens = [
        turn_token(&w, &h, "capability:echo", None).await,
        h.ring
            .mint_delegation(&service, Duration::from_secs(120))
            .unwrap(),
    ];
    for token in &tokens {
        for (method, path) in [
            ("GET", "/v1/agent-runs".to_string()),
            ("GET", run_path(id)),
            ("POST", format!("{}/cancel", run_path(id))),
        ] {
            let (status, _, v) = call(&h, method, &path, token, None).await;
            assert_eq!(
                (status, code(&v).as_str()),
                (403, "wrong_kind"),
                "{method} {path}: {v}"
            );
        }
    }
    assert_eq!(task_state(&w, id).await.0, "running");
}

#[tokio::test]
async fn reads_after_parent_ended_are_task_ended_401() {
    let (w, h) = http_world().await;
    let id = child(&w, "scan").await;
    task::admin_cancel_task(&w.pool, w.parent.id, w.alice)
        .await
        .unwrap();
    for (method, path) in [
        ("GET", "/v1/agent-runs".to_string()),
        ("GET", run_path(id)),
        ("POST", format!("{}/cancel", run_path(id))),
    ] {
        let (status, _, v) = call(&h, method, &path, &h.token(&w), None).await;
        assert_eq!(
            (status, code(&v).as_str()),
            (401, "task_ended"),
            "{method} {path}: {v}"
        );
    }
}

#[tokio::test]
async fn wrong_method_is_405() {
    let (w, h) = http_world().await;
    let id = child(&w, "scan").await;
    for (method, path) in [
        ("DELETE", "/v1/agent-runs".to_string()),
        ("POST", run_path(id)),
        ("PUT", run_path(id)),
        ("GET", format!("{}/cancel", run_path(id))),
    ] {
        let (status, _, _) = call(&h, method, &path, &h.token(&w), None).await;
        assert_eq!(status, 405, "{method} {path}");
    }
}

// ------------------------------------------------------------------------------------------------ Task 12: end to end

/// Polls until `check` holds (a detached write or a watcher has no await point to join); never a fixed sleep.
async fn eventually<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    tokio::time::timeout(WAIT, async {
        while !check().await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("never became true: {what}"));
}

/// The agent pass alone, bounded: claims the pending runs and spawns them without awaiting them.
async fn start_runs(w: &W) {
    tokio::time::timeout(WAIT, agent_pass(&w.deps))
        .await
        .expect("the agent pass must not hang");
}

async fn idle(w: &W) {
    tokio::time::timeout(WAIT, w.deps.background.wait_agents_idle())
        .await
        .expect("the runs drain");
}

async fn run_status(pool: &PgPool, id: Uuid) -> String {
    sqlx::query_scalar("SELECT status FROM agent_run WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// `(status, cancelled_by, cancel_reason)` of task `id`.
async fn task_end(pool: &PgPool, id: Uuid) -> (String, Option<String>, Option<String>) {
    sqlx::query_as("SELECT status, cancelled_by, cancel_reason FROM task WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

fn call_plain(id: &str) -> Vec<StreamEvent> {
    common::tool_call(id, "plain", json!({}))
}

fn done_content() -> serde_json::Value {
    json!([{"type": "text", "text": "parent result"}])
}

/// Completes the parent the way the capability's complete route does (`is_error` true: a failed completion).
async fn complete_parent(w: &W, is_error: bool) {
    let done = task::complete_task(
        &w.pool,
        "capability",
        "echo",
        "parent-1",
        &done_content(),
        is_error,
        task::ResultFiltered::None,
    )
    .await
    .unwrap();
    assert!(
        matches!(done, task::CompleteOutcome::Completed(_)),
        "{done:?}"
    );
}

/// One of the writers that ends the parent task.
async fn end_parent(w: &W, writer: &str) {
    let (pool, parent) = (&w.pool, w.parent.id);
    match writer {
        "admin_cancel" => {
            task::admin_cancel_task(pool, parent, w.alice)
                .await
                .unwrap();
        }
        "model_tool" => {
            let ctx = common::turn_ctx(pool, w.alice, "chan-1", "c1").await;
            let out = CancelTaskBuiltin::new(pool.clone())
                .call(
                    &ctx,
                    json!({"task_id": parent.0.to_string()}),
                    CallMeta { group_size: 1 },
                )
                .await
                .unwrap();
            assert_eq!(out["status"], "cancelled", "{out}");
        }
        "complete_task" => complete_parent(w, false).await,
        "complete_task_failed" => complete_parent(w, true).await,
        "timeout" => {
            sqlx::query("UPDATE task SET deadline_at = now() - interval '1 second' WHERE id = $1")
                .bind(parent.0)
                .execute(pool)
                .await
                .unwrap();
            let timed_out = task::timeout_overdue(pool, 10).await.unwrap();
            assert_eq!(timed_out, vec![parent], "only the parent is overdue");
        }
        "capability_cancel" => {
            let out = task::cancel_task_labelled(
                pool,
                parent,
                w.alice,
                "capability:echo",
                "capability:echo",
            )
            .await
            .unwrap();
            assert!(matches!(out, task::CancelTaskOutcome::Cancelled), "{out:?}");
        }
        "capability_removed" => {
            set_uses(w, json!({})).await;
            assert_eq!(
                task::cancel_removed_capabilities(pool, 10).await.unwrap(),
                1
            );
        }
        "system_cancel" => {
            assert!(task::cancel_task_system(pool, parent, "agent_start_failed")
                .await
                .unwrap());
        }
        other => panic!("unknown writer {other}"),
    }
    let (status, _, _) = task_end(pool, parent.0).await;
    assert_ne!(status, "running", "{writer}: the writer ended the parent");
}

const WRITERS: [&str; 8] = [
    "admin_cancel",
    "model_tool",
    "complete_task",
    "complete_task_failed",
    "timeout",
    "capability_cancel",
    "capability_removed",
    "system_cancel",
];

/// A world whose first model request is held, so a started child stays running; the watcher polls fast.
async fn held_world() -> W {
    world_opts(Opts {
        events: vec![reply("never")],
        poll: Some(Duration::from_millis(25)),
        hold_from: 1,
        ..Opts::default()
    })
    .await
}

#[tokio::test]
async fn cascade_parent_cancel_via_admin_model_tool_complete_route_and_timeout() {
    // One labelled case per writer: a failure names the writer.
    for writer in WRITERS {
        let w = held_world().await;
        let id = child(&w, "scan").await;
        start_runs(&w).await;
        w.gate.wait_entered(1).await;
        assert_eq!(
            run_status(&w.pool, id).await,
            "running",
            "{writer}: the run is running before the parent ends"
        );

        end_parent(&w, writer).await;

        assert_eq!(
            task_end(&w.pool, id).await,
            (
                "cancelled".to_string(),
                Some(format!("task:{}", w.parent.id.0)),
                Some("parent_ended".to_string())
            ),
            "{writer}: the child task is cancelled by the parent's end"
        );
        let audited = count(
            &w.pool,
            &format!(
                "SELECT count(*) FROM authz_audit WHERE resource = 'task:{id}' AND reason = 'task cancelled: parent task ended'"
            ),
        )
        .await;
        assert_eq!(audited, 1, "{writer}: the cascade is audited once");
        // The run is ended by its own watcher, which notices the task row.
        let pool = w.pool.clone();
        eventually(&format!("{writer}: the run ends cancelled"), || {
            let pool = pool.clone();
            async move { run_status(&pool, id).await == "cancelled" }
        })
        .await;
        idle(&w).await;
    }
}

#[tokio::test]
async fn cascade_pending_child_is_ended_by_the_pass() {
    let w = world(vec![]).await;
    let id = child(&w, "scan").await;
    assert_eq!(run_status(&w.pool, id).await, "pending");
    task::admin_cancel_task(&w.pool, w.parent.id, w.alice)
        .await
        .unwrap();
    assert_eq!(
        task_end(&w.pool, id).await.2.as_deref(),
        Some("parent_ended")
    );
    assert_eq!(
        run_status(&w.pool, id).await,
        "pending",
        "the cascade ends the task, not the run row"
    );
    start_runs(&w).await;
    assert_eq!(run_status(&w.pool, id).await, "cancelled");
    assert_eq!(w.llm.requests().len(), 0, "the run never reached the model");
    idle(&w).await;
}

/// The lock key the held-insert trigger waits on.
const HOLD_KEY: i64 = 7_402_011;

/// Polls `pg_stat_activity` until a backend of this database waits on a lock (`wait_event_type = 'Lock'`).
async fn wait_blocked(pool: &PgPool) {
    eventually("a backend waits on a lock", || async {
        count(
            pool,
            "SELECT count(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock' AND datname = current_database()",
        )
        .await
            > 0
    })
    .await;
}

#[tokio::test]
async fn start_racing_parent_end_leaves_no_running_orphan() {
    let w = world(vec![]).await;
    // The insert of the `agent_run` row waits for an advisory lock the test holds. The run insert is inside the start transaction, which
    // holds the parent row, so the parent's end waits for the start to commit; the cascade then cancels the child it just created.
    sqlx::query("CREATE FUNCTION hold_run_insert() RETURNS trigger AS $$ BEGIN PERFORM pg_advisory_xact_lock(7402011); RETURN NEW; END $$ LANGUAGE plpgsql")
        .execute(&w.pool)
        .await
        .unwrap();
    sqlx::query("CREATE TRIGGER hold_run_insert BEFORE INSERT ON agent_run FOR EACH ROW EXECUTE FUNCTION hold_run_insert()")
        .execute(&w.pool)
        .await
        .unwrap();
    let mut held = w.pool.acquire().await.unwrap();
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(HOLD_KEY)
        .execute(&mut *held)
        .await
        .unwrap();

    let launcher = w.launcher.clone();
    let req = request(&w, "scan");
    let racing = tokio::spawn(async move { launcher.start_background(req).await });
    wait_blocked(&w.pool).await;
    assert_eq!(
        (agent_tasks(&w.pool).await, run_rows(&w.pool).await),
        (0, 0),
        "neither row is visible before the start commits"
    );
    let (pool, parent, alice) = (w.pool.clone(), w.parent.id, w.alice);
    let ending = tokio::spawn(async move { task::admin_cancel_task(&pool, parent, alice).await });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(
        !ending.is_finished(),
        "the parent's end waits for the start"
    );
    sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(HOLD_KEY)
        .execute(&mut *held)
        .await
        .unwrap();
    let outcome = tokio::time::timeout(WAIT, racing)
        .await
        .expect("the start returns")
        .unwrap();
    tokio::time::timeout(WAIT, ending)
        .await
        .expect("the parent's end returns")
        .unwrap()
        .unwrap();
    let id = started(outcome).run.row.id;

    assert_eq!(
        task_end(&w.pool, id).await,
        (
            "cancelled".to_string(),
            Some(format!("task:{}", w.parent.id.0)),
            Some("parent_ended".to_string())
        )
    );
    assert_eq!(
        run_status(&w.pool, id).await,
        "pending",
        "the run row committed with the task, before the parent's end"
    );
    start_runs(&w).await;
    assert_eq!(run_status(&w.pool, id).await, "cancelled");
    assert_eq!(
        count(
            &w.pool,
            "SELECT count(*) FROM task WHERE source = 'agent' AND status = 'running'"
        )
        .await,
        0,
        "no running orphan task"
    );
    assert_eq!(
        count(
            &w.pool,
            "SELECT count(*) FROM agent_run WHERE status IN ('pending', 'running')"
        )
        .await,
        0,
        "no live run"
    );
    assert_eq!(w.llm.requests().len(), 0);
}

#[tokio::test]
async fn engine_completes_parent_with_running_and_unread_children() {
    // Request 1 answers the first child; request 2 (the second child's) is held, so that child is still running.
    let w = world_opts(Opts {
        events: vec![reply("REPORT: first done"), reply("never")],
        poll: Some(Duration::from_millis(25)),
        hold_from: 2,
        ..Opts::default()
    })
    .await;
    let h = serve(&w, |s| s, true).await;
    let unread = child(&w, "first").await;
    run_pending(&w).await;
    assert_eq!(task_end(&w.pool, unread).await.0, "completed");
    let running = child(&w, "second").await;
    start_runs(&w).await;
    w.gate.wait_entered(2).await;
    let token = h.token(&w);
    let (status, _, v) = call(&h, "GET", &run_path(unread), &token, None).await;
    assert_eq!(status, 200, "positive control: the engine can read: {v}");

    complete_parent(&w, false).await;

    assert_eq!(
        task_end(&w.pool, running).await,
        (
            "cancelled".to_string(),
            Some(format!("task:{}", w.parent.id.0)),
            Some("parent_ended".to_string())
        ),
        "completing the parent cancels its running child"
    );
    assert_eq!(
        task_end(&w.pool, unread).await.0,
        "completed",
        "a finished child is untouched"
    );
    // The engine's token is refused on every route now.
    let list = "/v1/agent-runs";
    for (method, path) in [
        ("GET", run_path(unread)),
        ("GET", run_path(running)),
        ("GET", list.to_string()),
        ("POST", format!("{}/cancel", run_path(running))),
    ] {
        let (status, _, v) = call(&h, method, &path, &token, Some("{}")).await;
        assert_eq!(
            (status, code(&v).as_str()),
            (401, "task_ended"),
            "{method} {path}: {v}"
        );
    }
    let (status, v) = h.post(&token, None, &bg_body()).await;
    assert_eq!((status, code(&v).as_str()), (401, "task_ended"), "{v}");
    // The unread result is still stored (store level; the admin views of it are Task 13's).
    let row = task::get_task(&w.pool, TaskId(unread))
        .await
        .unwrap()
        .unwrap();
    assert!(row.result_content.is_some(), "the result is kept");
    let text = task::api_result_text(&w.pool, unread)
        .await
        .unwrap()
        .expect("the unread result text");
    assert!(text.contains("first done"), "{text}");
    let pool = w.pool.clone();
    eventually("the cancelled child's run ends", || {
        let pool = pool.clone();
        async move { run_status(&pool, running).await == "cancelled" }
    })
    .await;
    idle(&w).await;
}

#[tokio::test]
async fn child_deadline_never_exceeds_parent_and_ends_timed_out() {
    let mut profile = general();
    profile.default_deadline_seconds = 86_400;
    let w = world_opts(Opts {
        events: vec![reply("never")],
        poll: Some(Duration::from_millis(25)),
        hold_from: 1,
        ..Opts::default()
    })
    .await;
    agent_profile::put(&w.pool, &profile).await.unwrap();
    sqlx::query("UPDATE task SET deadline_at = now() + interval '90 seconds' WHERE id = $1")
        .bind(w.parent.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let mut req = request(&w, "scan");
    req.deadline_seconds = Some(86_400);
    let id = started(start(&w, req).await).run.row.id;
    let mut default = request(&w, "scan");
    default.deadline_seconds = None;
    let by_default = started(start(&w, default).await).run.row.id;
    let parent = task::get_task(&w.pool, w.parent.id).await.unwrap().unwrap();
    for run in [id, by_default] {
        let child = task::get_task(&w.pool, TaskId(run)).await.unwrap().unwrap();
        assert!(
            child.deadline_at <= parent.deadline_at,
            "{} > {}",
            child.deadline_at,
            parent.deadline_at
        );
    }
    // Only the first child runs on: the second was a check of the profile default.
    task::cancel_task_labelled(
        &w.pool,
        TaskId(by_default),
        w.alice,
        "capability:echo",
        "capability:echo",
    )
    .await
    .unwrap();
    // Advance the clock: the parent and the child are both a second from their deadline.
    start_runs(&w).await;
    w.gate.wait_entered(1).await;
    sqlx::query("UPDATE task SET deadline_at = now() + interval '1 second' WHERE id = ANY($1)")
        .bind(vec![w.parent.id.0, id])
        .execute(&w.pool)
        .await
        .unwrap();
    let pool = w.pool.clone();
    eventually("the run ends timed_out", || {
        let pool = pool.clone();
        async move { run_status(&pool, id).await == "timed_out" }
    })
    .await;
    idle(&w).await;
}

#[tokio::test]
async fn execution_uses_parent_conversation_user_and_channel() {
    let w = world_opts(Opts {
        events: vec![vec![
            StreamEvent::usage(10, Some(3)),
            StreamEvent::TextDelta("REPORT: ok".into()),
            StreamEvent::End {
                stop_reason: "end_turn".into(),
            },
        ]],
        ..Opts::default()
    })
    .await;
    let id = child(&w, "scan").await;
    run_pending(&w).await;

    let run = agent_run::get(&w.pool, id).await.unwrap().unwrap();
    assert_eq!(
        (
            run.principal,
            run.conversation_id,
            run.channel_instance_id.as_str(),
            run.conversation_ref.as_str(),
            run.status.as_str()
        ),
        (w.alice.0, w.conv.0, "chan-1", "c1", "completed"),
        "the run is the parent's user's, in the parent's conversation and channel"
    );
    let req = &w.llm.requests()[0];
    assert_eq!(
        req.messages[0].content,
        json!("scan"),
        "the model got the task"
    );
    let pool = w.pool.clone();
    eventually("the usage is recorded", || {
        let pool = pool.clone();
        async move { count(&pool, "SELECT count(*) FROM llm_usage").await == 1 }
    })
    .await;
    let usage: (Uuid, Option<String>, Option<Uuid>, Option<Uuid>, String) = sqlx::query_as(
        "SELECT principal, channel_instance_id, conversation_id, agent_run_id, source FROM llm_usage",
    )
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(
        usage,
        (
            w.alice.0,
            Some("chan-1".to_string()),
            Some(w.conv.0),
            Some(id),
            "agent".to_string()
        ),
        "the usage is charged to the parent's user"
    );
}

const GUARD_URL: &str = "http://guard.test/mcp";
const CALL_HOOK: &str = "kubeclaw.on_tool_call";
const RESULT_HOOK: &str = "kubeclaw.on_tool_result";

fn ok_result() -> kubeclaw_coordinator::capability::CallResult {
    kubeclaw_coordinator::capability::CallResult {
        content: json!([]),
        is_error: false,
        structured_content: None,
    }
}

/// A guard capability answering both inner hooks.
fn guard_cap() -> FakeCapability {
    FakeCapability::new(vec![], HashMap::new())
        .with_endpoint_answer(GUARD_URL, CALL_HOOK, ok_result(), None)
        .with_endpoint_answer(GUARD_URL, RESULT_HOOK, ok_result(), None)
}

async fn seed_guard(w: &W, hooks: &[&str]) {
    common::seed_capability(&w.pool, "guard", GUARD_URL, hooks).await;
    grant_both(&w.pool, &w.alice, "chan-1", "capability:guard").await;
}

/// The hook payloads the guard saw for calls of `plain`.
fn guard_payloads(cap: &FakeCapability) -> Vec<serde_json::Value> {
    cap.arguments()
        .into_iter()
        .filter(|(endpoint, a)| endpoint == GUARD_URL && a["tool"] == "plain")
        .map(|(_, a)| a)
        .collect()
}

fn assert_started_via(payloads: &[serde_json::Value], what: &str) {
    assert!(!payloads.is_empty(), "{what}: the guard saw the inner call");
    for payload in payloads {
        assert_eq!(
            payload["agent_started_via"], "capability:echo",
            "{what}: {payload}"
        );
        assert_eq!(payload["turn_kind"], "agent_run", "{what}: {payload}");
    }
}

/// A second coordinator process on the same database.
struct Peer {
    deps: Arc<TurnDeps>,
    llm: Arc<FakeLlm>,
    cap: Arc<FakeCapability>,
}

fn peer(w: &W, events: Vec<Vec<StreamEvent>>, cap: FakeCapability) -> Peer {
    let llm = Arc::new(FakeLlm::scripted(events));
    let cap = Arc::new(cap);
    let mut deps = rich_deps(
        w.pool.clone(),
        llm.clone(),
        cap.clone(),
        Arc::new(RecordingSink::default()),
    );
    deps.jobs = plain_jobs();
    deps.background = Arc::new(BackgroundJobs::new(BackgroundConfig {
        poll_interval: Duration::from_millis(25),
        ..Default::default()
    }));
    Peer {
        deps: Arc::new(deps),
        llm,
        cap,
    }
}

impl Peer {
    /// One agent pass (recovers the expired runs and starts the pending ones), then every run drained.
    async fn recover_and_finish(&self) {
        tokio::time::timeout(WAIT, agent_pass(&self.deps))
            .await
            .expect("the peer's agent pass");
        tokio::time::timeout(WAIT, self.deps.background.wait_agents_idle())
            .await
            .expect("the peer's runs drain");
    }
}

/// `w`'s process dies: no heartbeat, no self-stop, and its lease has lapsed.
async fn kill(w: &W) {
    w.deps.background.pause_heartbeat(true);
    w.deps.background.disable_self_stop(true);
    sqlx::query("UPDATE agent_run SET lease_until = now() - interval '1 second' WHERE task_id IS NOT NULL AND status = 'running'")
        .execute(&w.pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn inner_hook_payload_carries_agent_started_via() {
    // Without a restart.
    let w = world_opts(Opts {
        events: vec![call_plain("t1"), reply("REPORT")],
        cap: Some(guard_cap()),
        ..Opts::default()
    })
    .await;
    seed_guard(&w, &[CALL_HOOK, RESULT_HOOK]).await;
    child(&w, "scan").await;
    run_pending(&w).await;
    assert_started_via(&guard_payloads(&w.cap), "first run");

    // After a resume: the first process dies in its second model request; the second process finishes the run with a new tool call.
    let w = world_opts(Opts {
        events: vec![call_plain("t1"), reply("held")],
        poll: Some(Duration::from_millis(25)),
        hold_from: 2,
        cap: Some(guard_cap()),
        ..Opts::default()
    })
    .await;
    seed_guard(&w, &[CALL_HOOK, RESULT_HOOK]).await;
    let id = child(&w, "scan").await;
    start_runs(&w).await;
    w.gate.wait_entered(2).await;
    assert_started_via(&guard_payloads(&w.cap), "before the restart");
    let b = peer(&w, vec![call_plain("t2"), reply("REPORT")], guard_cap());
    kill(&w).await;
    b.recover_and_finish().await;
    assert_eq!(run_status(&w.pool, id).await, "completed");
    let after = guard_payloads(&b.cap);
    assert_eq!(
        after.len(),
        2,
        "the resumed run's one new call reached the guard (call and result), the stored one was not replayed: {after:?}"
    );
    assert_started_via(&after, "after the resume");
}

#[tokio::test]
async fn approvals_are_excluded() {
    let w = world_opts(Opts {
        events: vec![common::tool_call("g1", "gated", json!({})), reply("REPORT")],
        ..Opts::default()
    })
    .await;
    common::insert_tool(&w.pool, "gated").await;
    sqlx::query("UPDATE tool_manifest SET requires_approval = true WHERE name = 'gated'")
        .execute(&w.pool)
        .await
        .unwrap();
    grant_both(&w.pool, &w.alice, "chan-1", "tool:gated").await;
    let run = started(start(&w, request(&w, "scan")).await);
    let tools = run.run.row.effective_tools.to_string();
    assert!(tools.contains("plain"), "positive control: {tools}");
    assert!(
        !tools.contains("gated"),
        "a gated tool is not offered: {tools}"
    );
    assert!(!run.run.row.approval_reachable);
    run_pending(&w).await;
    let seen: Vec<String> = w.llm.requests()[0]
        .tools
        .iter()
        .map(|t| t.name.clone())
        .collect();
    assert!(!seen.contains(&"gated".to_string()), "{seen:?}");
    assert_eq!(
        count(&w.pool, "SELECT count(*) FROM approval_request").await,
        0,
        "the model's call of the gated tool created no approval request"
    );
    assert_eq!(
        run_status(&w.pool, run.run.row.id).await,
        "completed",
        "the run ended instead of parking"
    );
}

#[tokio::test]
async fn completed_child_no_followup_no_outbox_no_notice_parent_one_followup() {
    // The child calls a tool (an inner guard notice), reports; the parent's follow-up is the third model answer.
    let w = world_opts(Opts {
        events: vec![
            call_plain("t1"),
            reply("REPORT: child done"),
            reply("all done"),
        ],
        cap: Some(
            FakeCapability::new(vec![], HashMap::new())
                .with_endpoint_answer(GUARD_URL, RESULT_HOOK, ok_result(), None)
                .with_notice_per_tool_use(GUARD_URL, RESULT_HOOK, "seen-"),
        ),
        ..Opts::default()
    })
    .await;
    seed_guard(&w, &[RESULT_HOOK]).await;
    common::seed_capability(
        &w.pool,
        "notifier",
        "http://notifier.test/mcp",
        &["kubeclaw.on_task_complete"],
    )
    .await;
    let id = child(&w, "scan").await;
    run_pending(&w).await;
    assert_eq!(task_end(&w.pool, id).await.0, "completed");

    let notices: Vec<(String, String)> = sqlx::query_as("SELECT hook, text FROM hook_notice")
        .fetch_all(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        notices,
        vec![("kubeclaw/on_tool_result".to_string(), "seen-t1".to_string())],
        "the inner guard notice of the child's tool call is delivered; the child's end queues none"
    );

    complete_parent(&w, false).await;
    let outbox = |task: Uuid| {
        let pool = w.pool.clone();
        async move {
            count(
                &pool,
                &format!("SELECT count(*) FROM task_event_outbox WHERE task_id = '{task}'"),
            )
            .await
        }
    };
    assert_eq!(
        outbox(id).await,
        0,
        "no on_task_complete outbox row for the child"
    );
    assert_eq!(outbox(w.parent.id.0).await, 1, "one for the parent");

    let outcomes = tokio::time::timeout(WAIT, task_tick_and_wait(&w.deps))
        .await
        .expect("a tick");
    let of = |t: Uuid| {
        outcomes
            .iter()
            .filter(|(i, _)| i.0 == t)
            .map(|(_, o)| o.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(of(id), vec![DeliveryOutcome::Caller]);
    assert_eq!(
        of(w.parent.id.0),
        vec![DeliveryOutcome::Started],
        "{outcomes:?}"
    );
    assert_eq!(
        w.sink.starts().len(),
        1,
        "exactly one follow-up turn: the parent's"
    );
    assert_eq!(
        w.llm.requests().len(),
        3,
        "the child's two requests and the parent's follow-up"
    );
    assert_eq!(
        count(
            &w.pool,
            "SELECT count(*) FROM hook_notice WHERE hook = 'kubeclaw/on_task_complete'"
        )
        .await,
        0,
        "no completion notice"
    );
}

#[tokio::test]
async fn disabled_user_child_ends_caller_without_deny_row() {
    let w = world(vec!["REPORT: done"]).await;
    let id = child(&w, "scan").await;
    run_pending(&w).await;
    assert_eq!(task_end(&w.pool, id).await.0, "completed");
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(w.alice.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let denies_before = denies(&w).await;

    let outcomes = tokio::time::timeout(WAIT, task_tick_and_wait(&w.deps))
        .await
        .expect("a tick");
    assert_eq!(outcomes, vec![(TaskId(id), DeliveryOutcome::Caller)]);
    let (delivery, reason): (String, Option<String>) =
        sqlx::query_as("SELECT delivery_status, delivery_reason FROM task WHERE id = $1")
            .bind(id)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(
        (delivery.as_str(), reason.as_deref()),
        ("undeliverable", Some("caller"))
    );
    assert_eq!(
        count(
            &w.pool,
            "SELECT count(*) FROM authz_audit WHERE reason = 'principal_disabled'"
        )
        .await,
        0,
        "no principal_disabled row"
    );
    assert_eq!(denies(&w).await, denies_before, "no deny row at all");
}

#[tokio::test]
async fn children_hidden_from_model_tools_visible_to_admin() {
    use kubeclaw_coordinator::task::tools::{JoinTasksBuiltin, ListTasksBuiltin};
    let w = world(vec![]).await;
    let id = child(&w, "scan").await;
    let other = running_task(&w.pool, w.alice, "c1", "parent-2").await;
    let ctx = common::turn_ctx(&w.pool, w.alice, "chan-1", "c1").await;
    let meta = || CallMeta { group_size: 1 };

    let listed = ListTasksBuiltin::new(w.pool.clone())
        .call(&ctx, json!({}), meta())
        .await
        .unwrap()
        .to_string();
    assert!(
        listed.contains(&w.parent.id.0.to_string()),
        "control: {listed}"
    );
    assert!(
        !listed.contains(&id.to_string()),
        "list_tasks omits the child: {listed}"
    );

    let cancel = CancelTaskBuiltin::new(w.pool.clone())
        .call(&ctx, json!({"task_id": id.to_string()}), meta())
        .await
        .unwrap_err()
        .to_string();
    assert!(cancel.contains("no such task"), "{cancel}");
    assert_eq!(
        task_end(&w.pool, id).await.0,
        "running",
        "the child was not cancelled"
    );

    let join = JoinTasksBuiltin::new(w.pool.clone())
        .call(
            &ctx,
            json!({"task_ids": [id.to_string(), other.id.0.to_string()]}),
            meta(),
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(
        join.contains("no such task"),
        "join_tasks refuses the child: {join}"
    );

    // The operator's store-level view shows it with its parent.
    let all = task::list_tasks_admin(&w.pool, None, None, 50, None, None, None, None)
        .await
        .unwrap();
    let row = all
        .iter()
        .find(|t| t.id.0 == id)
        .expect("the admin list shows the child");
    assert_eq!(
        (row.source.as_str(), row.parent_task_id),
        ("agent", Some(w.parent.id.0))
    );
    let of_parent = task::list_tasks_admin(
        &w.pool,
        None,
        None,
        50,
        None,
        Some(w.parent.id.0),
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        of_parent.iter().map(|t| t.id.0).collect::<Vec<_>>(),
        vec![id]
    );
}

async fn stored_reachable(pool: &PgPool, id: Uuid) -> bool {
    sqlx::query_scalar("SELECT approval_reachable FROM agent_run WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn opted_in_start_stores_approval_reachable_true() {
    let w = world_opts(Opts::default()).await;
    seed_gated(&w).await;
    let mut req = request(&w, "scan");
    req.approvals = true;
    let run = started(start(&w, req).await);
    assert!(run.run.row.approval_reachable);
    assert!(stored_reachable(&w.pool, run.run.row.id).await);
    let tools = run.run.row.effective_tools.to_string();
    assert!(
        tools.contains("gated") && tools.contains("plain"),
        "{tools}"
    );
    // The twin: opt-in off is unchanged.
    let w = world_opts(Opts::default()).await;
    seed_gated(&w).await;
    let run = started(start(&w, request(&w, "scan")).await);
    assert!(!stored_reachable(&w.pool, run.run.row.id).await);
    assert!(!run.run.row.effective_tools.to_string().contains("gated"));
}

#[tokio::test]
async fn opt_in_still_narrowed_by_the_ceiling_and_grants() {
    let w = world_opts(Opts::default()).await;
    seed_gated(&w).await;
    let mut req = request(&w, "scan");
    req.approvals = true;
    req.ceiling = Some(vec!["plain".into()]);
    let run = started(start(&w, req).await);
    let tools = run.run.row.effective_tools.to_string();
    assert!(
        tools.contains("plain") && !tools.contains("gated"),
        "the ceiling narrows: {tools}"
    );
    assert!(
        stored_reachable(&w.pool, run.run.row.id).await,
        "the flag is still stored"
    );
    // Without the user's grant the gated tool is absent although opted in.
    let w = world_opts(Opts::default()).await;
    common::insert_tool(&w.pool, "gated").await;
    sqlx::query("UPDATE tool_manifest SET requires_approval = true WHERE name = 'gated'")
        .execute(&w.pool)
        .await
        .unwrap();
    let mut req = request(&w, "scan");
    req.approvals = true;
    let run = started(start(&w, req).await);
    assert!(!run.run.row.effective_tools.to_string().contains("gated"));
}

#[tokio::test]
async fn resume_keeps_the_stored_flag_after_the_manifest_drops_it() {
    let w = world_opts(Opts {
        events: vec![call_plain("t1"), reply("held")],
        poll: Some(Duration::from_millis(25)),
        hold_from: 2,
        ..Opts::default()
    })
    .await;
    let mut req = request(&w, "scan");
    req.approvals = true;
    let id = started(start(&w, req).await).run.row.id;
    start_runs(&w).await;
    w.gate.wait_entered(2).await;
    set_uses(&w, json!({"tasks": true, "agents": ["general"]})).await;
    let b = peer(
        &w,
        vec![reply("REPORT")],
        FakeCapability::new(vec![], HashMap::new()),
    );
    kill(&w).await;
    b.recover_and_finish().await;
    assert_eq!(run_status(&w.pool, id).await, "completed");
    assert!(
        stored_reachable(&w.pool, id).await,
        "the flag is read from the row, never recomputed"
    );
}

#[tokio::test]
async fn start_body_with_an_approvals_key_is_still_unknown_key_400() {
    let (w, h) = http_world().await;
    set_uses(
        &w,
        json!({"tasks": true, "agents": [{"profile": "general", "approvals": true}]}),
    )
    .await;
    let mut body = bg_body();
    body["approvals"] = json!(true);
    let (status, v) = h.post(&h.token(&w), None, &body).await;
    assert_eq!(status, 400, "{v}");
    assert_eq!(run_rows(&w.pool).await, 0);
}

async fn snapshot_max_iterations(pool: &PgPool, id: &str) -> Option<String> {
    sqlx::query_scalar(
        "SELECT profile_snapshot->>'max_iterations' FROM agent_run WHERE id = $1::uuid",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_background_start_can_lower_max_iterations() {
    let (w, h) = http_world().await;
    let mut body = bg_body();
    body["max_iterations"] = json!(2);
    let (status, v) = h.post(&h.token(&w), None, &body).await;
    assert_eq!(status, 202, "{v}");
    assert_eq!(
        snapshot_max_iterations(&w.pool, v["id"].as_str().unwrap())
            .await
            .as_deref(),
        Some("2")
    );
    // Twin: without it the run keeps the profile's value.
    let (status, v) = h.start(&w, None).await;
    assert_eq!(status, 202, "{v}");
    assert_eq!(
        snapshot_max_iterations(&w.pool, v["id"].as_str().unwrap())
            .await
            .as_deref(),
        Some("10")
    );
}

#[tokio::test]
async fn max_iterations_above_the_profile_is_a_400_and_starts_nothing() {
    let (w, h) = http_world().await;
    bucket(&w, "agent_run", 5).await;
    bucket(&w, "task_create", 5).await;
    let nested_before = parent_nested_calls(&w).await;
    let mut body = bg_body();
    body["max_iterations"] = json!(11);
    let (status, v) = h.post(&h.token(&w), Some("k"), &body).await;
    assert_eq!(status, 400, "{v}");
    assert_eq!(v["error"]["type"], "invalid_request_error", "{v}");
    assert_eq!(
        v["error"]["message"],
        "invalid_max_iterations: max_iterations is above this profile's limit"
    );
    assert_eq!(run_rows(&w.pool).await, 0);
    assert_eq!(
        denies(&w).await,
        vec![(
            "agent:general".to_string(),
            "invalid_max_iterations".to_string()
        )],
        "one deny row, with the refusal's code"
    );
    // Nothing was spent: the parent's nested-call budget and both quota buckets are untouched.
    assert_eq!(parent_nested_calls(&w).await, nested_before);
    assert_eq!(
        (
            tokens(&w, "agent_run").await,
            tokens(&w, "task_create").await
        ),
        (5.0, 5.0)
    );
    // The key was not burned: the same key with a value within the limit starts the run.
    body["max_iterations"] = json!(10);
    let (status, v) = h.post(&h.token(&w), Some("k"), &body).await;
    assert_eq!(status, 202, "{v}");
}

#[tokio::test]
async fn a_malformed_max_iterations_is_a_400_invalid_max_iterations() {
    let (w, h) = http_world().await;
    for bad in [json!(0), json!("2")] {
        let mut body = bg_body();
        body["max_iterations"] = bad.clone();
        let (status, v) = h.post(&h.token(&w), None, &body).await;
        assert_eq!(status, 400, "{bad}: {v}");
        assert_eq!(
            v["error"]["message"],
            "invalid_max_iterations: max_iterations must be an integer from 1 to 100",
            "{bad}"
        );
    }
    assert_eq!(run_rows(&w.pool).await, 0);
    // One deny row: the second identical refusal falls in the audit dedup window.
    assert_eq!(
        denies(&w).await,
        vec![(
            "agent-runs".to_string(),
            "invalid_max_iterations".to_string()
        )]
    );
    // A foreground (Turn token) body cannot carry it.
    let token = turn_token(&w, &h, "capability:echo", None).await;
    let (status, v) = h
        .post(
            &token,
            None,
            &json!({"profile": "general", "task": "scan", "max_iterations": 2}),
        )
        .await;
    assert_eq!(status, 400, "{v}");
    assert_eq!(
        v["error"]["message"],
        "invalid_request_error: max_iterations needs background: true"
    );
}

#[tokio::test]
async fn gateway_start_reads_the_live_manifest() {
    let (w, h) = http_world().await;
    set_uses(
        &w,
        json!({"tasks": true, "agents": [{"profile": "general", "approvals": true}]}),
    )
    .await;
    let (status, v) = h.start(&w, None).await;
    assert_eq!(status, 202, "{v}");
    let on: Uuid = v["id"].as_str().unwrap().parse().unwrap();
    assert!(stored_reachable(&w.pool, on).await);
    set_uses(&w, json!({"tasks": true, "agents": ["general"]})).await;
    let (status, v) = h.start(&w, None).await;
    assert_eq!(status, 202, "{v}");
    let off: Uuid = v["id"].as_str().unwrap().parse().unwrap();
    assert!(!stored_reachable(&w.pool, off).await);
    assert!(
        stored_reachable(&w.pool, on).await,
        "the earlier run keeps its flag"
    );
}

#[tokio::test]
async fn ceiling_survives_resume_and_profile_change() {
    let w = world_opts(Opts {
        events: vec![call_plain("t1"), reply("held")],
        poll: Some(Duration::from_millis(25)),
        hold_from: 2,
        ..Opts::default()
    })
    .await;
    common::insert_tool(&w.pool, "extra").await;
    grant_both(&w.pool, &w.alice, "chan-1", "tool:extra").await;
    let mut req = request(&w, "scan");
    req.ceiling = Some(vec!["plain".into()]);
    let id = started(start(&w, req).await).run.row.id;
    let names = |req: &kubeclaw_coordinator::llm::CompletionRequest| -> Vec<String> {
        req.tools.iter().map(|t| t.name.clone()).collect()
    };
    start_runs(&w).await;
    w.gate.wait_entered(2).await;
    let first = names(&w.llm.requests()[0]);
    assert!(first.contains(&"plain".to_string()), "{first:?}");
    assert!(
        !first.contains(&"extra".to_string()),
        "narrowed by the ceiling: {first:?}"
    );

    // The profile is deleted and the manifest entry removed mid-run: the running child goes on.
    assert!(agent_profile::delete(&w.pool, "general").await.unwrap());
    set_uses(&w, json!({"tasks": true})).await;
    assert_eq!(run_status(&w.pool, id).await, "running");
    assert_eq!(task_end(&w.pool, id).await.0, "running");

    // A resume keeps the narrowed list (it only narrows).
    let b = peer(
        &w,
        vec![reply("REPORT")],
        FakeCapability::new(vec![], HashMap::new()),
    );
    kill(&w).await;
    b.recover_and_finish().await;
    assert_eq!(run_status(&w.pool, id).await, "completed");
    let resumed = names(&b.llm.requests()[0]);
    assert!(resumed.contains(&"plain".to_string()), "{resumed:?}");
    assert!(!resumed.contains(&"extra".to_string()), "{resumed:?}");
    let stored: serde_json::Value =
        sqlx::query_scalar("SELECT effective_tools FROM agent_run WHERE id = $1")
            .bind(id)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(stored, json!(["plain"]));
}

#[tokio::test]
async fn resume_after_restart_second_turn_deps() {
    // A profile only this test uses, so the process-global metric counts nothing else.
    const PROFILE: &str = "resume_unique";
    let completed_before = kubeclaw_coordinator::turn::agent::run_metrics::runs_total(
        PROFILE,
        "background",
        "completed",
    );
    let w = world_opts(Opts {
        events: vec![call_plain("t1"), reply("held")],
        poll: Some(Duration::from_millis(25)),
        hold_from: 2,
        ..Opts::default()
    })
    .await;
    let mut unique = general();
    unique.name = PROFILE.into();
    agent_profile::put(&w.pool, &unique).await.unwrap();
    grant_both(&w.pool, &w.alice, "chan-1", &format!("agent:{PROFILE}")).await;
    let mut req = request(&w, "scan");
    req.profile = PROFILE.into();
    req.ceiling = Some(vec!["plain".into()]);
    let id = started(start(&w, req).await).run.row.id;
    start_runs(&w).await;
    w.gate.wait_entered(2).await;

    // The first process dies; the second TurnDeps (its own background supervisor) recovers the lease and finishes the run.
    let b = peer(
        &w,
        vec![reply("REPORT: after the restart")],
        FakeCapability::new(vec![], HashMap::new()),
    );
    kill(&w).await;
    b.recover_and_finish().await;

    assert_eq!(
        b.llm.requests().len(),
        1,
        "one model request after the resume"
    );
    let row: (String, i32, Option<String>, serde_json::Value) = sqlx::query_as(
        "SELECT status, resume_count, started_via, effective_tools FROM agent_run WHERE id = $1",
    )
    .bind(id)
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(
        row,
        (
            "completed".to_string(),
            1,
            Some("capability:echo".to_string()),
            json!(["plain"])
        ),
        "started_via and the narrowed ceiling are intact after the resume"
    );
    let t = task::get_task(&w.pool, TaskId(id)).await.unwrap().unwrap();
    assert_eq!(
        (t.status, t.parent_task_id),
        (task::TaskStatus::Completed, Some(w.parent.id.0))
    );
    assert!(
        task::api_result_text(&w.pool, id)
            .await
            .unwrap()
            .is_some_and(|text| text.contains("after the restart")),
        "the task holds the one result"
    );
    assert_eq!(
        count(
            &w.pool,
            &format!("SELECT count(*) FROM agent_run WHERE id = '{id}'")
        )
        .await,
        1,
        "one run row"
    );
    let completed_after = kubeclaw_coordinator::turn::agent::run_metrics::runs_total(
        PROFILE,
        "background",
        "completed",
    );
    assert_eq!(
        completed_after - completed_before,
        1,
        "runs_total counted the one completion"
    );
}

#[tokio::test]
async fn per_user_and_global_caps_count_children() {
    // The user's 20 running tasks (all sources): the parent, 4 children and 15 others.
    let limits = AgentRunLimits {
        max_per_task: 20,
        ..AgentRunLimits::default()
    };
    let w = world_with(vec![], Some(limits)).await;
    for i in 0..15 {
        running_task(&w.pool, w.alice, "c1", &format!("filler-{i}")).await;
    }
    let mut ids = vec![];
    for i in 0..4 {
        ids.push(
            started(start(&w, request(&w, &format!("run {i}"))).await)
                .run
                .row
                .id,
        );
    }
    let BackgroundRunOutcome::Capacity(text) = start(&w, request(&w, "one too many")).await else {
        panic!("expected Capacity: the children count toward the user's 20");
    };
    assert_eq!(text, "too many running background tasks (limit 20)");
    // Ending one child frees its slot.
    task::cancel_task_labelled(
        &w.pool,
        TaskId(ids[0]),
        w.alice,
        "capability:echo",
        "capability:echo",
    )
    .await
    .unwrap();
    started(start(&w, request(&w, "fits again")).await);

    // The global background cap counts children of every user.
    let limits = AgentRunLimits {
        max_background: 3,
        max_per_task: 20,
        ..AgentRunLimits::default()
    };
    let w = world_with(vec![], Some(limits)).await;
    for i in 0..2 {
        started(start(&w, request(&w, &format!("run {i}"))).await);
    }
    // A running agent task of another user takes the third global slot.
    let bob = common::insert_user(&w.pool, "bob").await;
    let other = running_task(&w.pool, bob, "c1", "bob-parent").await;
    sqlx::query(
        "UPDATE task SET source = 'agent', capability = 'general', external_id = $2, external_key = $2 WHERE id = $1",
    )
    .bind(other.id.0)
    .bind(task::agent_external_id(other.id.0))
    .execute(&w.pool)
    .await
    .unwrap();
    let BackgroundRunOutcome::Capacity(text) = start(&w, request(&w, "fourth")).await else {
        panic!("expected Capacity");
    };
    assert_eq!(text, "too many subagents are running; try later");
}

#[tokio::test]
async fn capability_service_epoch_rotation_ends_reads_not_runs() {
    let w = world(vec!["REPORT: done"]).await;
    let h = serve(&w, |s| s, true).await;
    let id = child(&w, "scan").await;
    let token = h.token(&w);
    let (status, _, v) = call(&h, "GET", &run_path(id), &token, None).await;
    assert_eq!(status, 200, "positive control: {v}");

    kubeclaw_store::identity::rotate_service_token_epoch(&w.pool, "echo")
        .await
        .unwrap()
        .expect("svc:echo exists");

    for (method, path) in [
        ("GET", run_path(id)),
        ("GET", format!("{}?wait=1", run_path(id))),
        ("GET", "/v1/agent-runs".to_string()),
        ("POST", format!("{}/cancel", run_path(id))),
    ] {
        let (status, _, v) = call(&h, method, &path, &token, Some("{}")).await;
        assert_eq!(
            (status, code(&v).as_str()),
            (401, "token_revoked"),
            "{method} {path}: {v}"
        );
    }
    let (status, v) = h.post(&token, None, &bg_body()).await;
    assert_eq!((status, code(&v).as_str()), (401, "token_revoked"), "{v}");
    // The run itself is not the token's: it goes on and completes.
    assert_eq!(task_end(&w.pool, id).await.0, "running");
    run_pending(&w).await;
    assert_eq!(run_status(&w.pool, id).await, "completed");
    assert_eq!(task_end(&w.pool, id).await.0, "completed");
}

#[tokio::test]
async fn capability_service_principal_disable_ends_reads_not_runs() {
    let w = world(vec!["REPORT: done"]).await;
    let h = serve(&w, |s| s, true).await;
    let id = child(&w, "scan").await;
    let token = h.token(&w);
    let (status, _, v) = call(&h, "GET", &run_path(id), &token, None).await;
    assert_eq!(status, 200, "positive control: {v}");

    let disabled =
        sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE username = 'svc:echo'"#)
            .execute(&w.pool)
            .await
            .unwrap()
            .rows_affected();
    assert_eq!(disabled, 1, "svc:echo exists");

    for (method, path) in [
        ("GET", run_path(id)),
        ("GET", format!("{}?wait=1", run_path(id))),
        ("GET", "/v1/agent-runs".to_string()),
        ("POST", format!("{}/cancel", run_path(id))),
    ] {
        let (status, _, v) = call(&h, method, &path, &token, Some("{}")).await;
        assert_eq!(
            (status, code(&v).as_str()),
            (403, "principal_disabled"),
            "{method} {path}: {v}"
        );
    }
    let (status, v) = h.post(&token, None, &bg_body()).await;
    assert_eq!(
        (status, code(&v).as_str()),
        (403, "principal_disabled"),
        "{v}"
    );
    // The run itself is not the service principal's: it goes on and completes.
    assert_eq!(task_end(&w.pool, id).await.0, "running");
    run_pending(&w).await;
    assert_eq!(run_status(&w.pool, id).await, "completed");
    assert_eq!(task_end(&w.pool, id).await.0, "completed");
}

// ------------------------------------------------------------------------------------------------ Task 12: gateway refusals and their audit rows

/// `(resource, reason, via)` of every deny row of alice (nothing is filtered out: a start writes no deny row of its own).
async fn gateway_denies(w: &W) -> Vec<(String, String, Option<String>)> {
    sqlx::query_as(
        "SELECT resource, reason, via FROM authz_audit WHERE principal = $1 AND verdict = 'deny' ORDER BY id",
    )
    .bind(w.alice.0)
    .fetch_all(&w.pool)
    .await
    .unwrap()
}

/// The one deny row a refused start wrote: `agent:general` with the refusal's code, `via` the capability.
async fn assert_one_deny(w: &W, code: &str) {
    let rows = gateway_denies(w).await;
    assert_eq!(
        rows,
        vec![(
            "agent:general".to_string(),
            code.to_string(),
            Some("capability:echo".to_string())
        )],
        "one deny row, with the refusal's code"
    );
}

#[tokio::test]
async fn http_per_user_cap_is_429_capacity_reached_audited() {
    let (w, h) = http_world().await;
    for i in 0..20 {
        running_task(&w.pool, w.alice, "c1", &format!("filler-{i}")).await;
    }
    let body = bg_body().to_string();
    let (status, headers, v) = call_post(&h, &h.token(&w), &body).await;
    assert_eq!(
        (
            status,
            v["error"]["type"].as_str(),
            v["error"]["message"].as_str()
        ),
        (
            429,
            Some("rate_limit_error"),
            Some("capacity_reached: too many running background tasks (limit 20)")
        ),
        "{v}"
    );
    assert_eq!(headers["retry-after"], "5");
    assert_one_deny(&w, "capacity_reached").await;
    assert_eq!(
        (agent_tasks(&w.pool).await, run_rows(&w.pool).await),
        (0, 0),
        "nothing written"
    );
    assert_eq!(parent_nested_calls(&w).await, 0, "no budget unit spent");
}

#[tokio::test]
async fn http_parent_not_running_is_409_audited() {
    let (w, h) = http_world().await;
    // The token is still good (the row is running in its channel and conversation), but the parent has lost its conversation row.
    sqlx::query("UPDATE task SET conversation_id = NULL WHERE id = $1")
        .bind(w.parent.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let (status, v) = h.start(&w, None).await;
    assert_eq!(
        (status, code(&v).as_str(), v["error"]["type"].as_str()),
        (409, "task_not_running", Some("invalid_request_error")),
        "{v}"
    );
    assert_one_deny(&w, "task_not_running").await;
    assert_eq!(
        (agent_tasks(&w.pool).await, run_rows(&w.pool).await),
        (0, 0)
    );
}

#[tokio::test]
async fn http_deadline_too_close_is_audited() {
    let (w, h) = http_world().await;
    sqlx::query("UPDATE task SET deadline_at = now() + interval '20 seconds' WHERE id = $1")
        .bind(w.parent.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let (status, v) = h.start(&w, None).await;
    assert_eq!(
        (status, code(&v).as_str()),
        (409, "task_deadline_too_close"),
        "{v}"
    );
    assert_one_deny(&w, "task_deadline_too_close").await;
}

#[tokio::test]
async fn http_too_many_runs_is_audited() {
    let limits = AgentRunLimits {
        max_per_task: 1,
        ..AgentRunLimits::default()
    };
    let w = world_with(vec![], Some(limits)).await;
    let h = serve(&w, |s| s, true).await;
    assert_eq!(h.start(&w, None).await.0, 202);
    assert!(
        gateway_denies(&w).await.is_empty(),
        "an accepted start writes no deny row"
    );
    let (status, v) = h.start(&w, None).await;
    assert_eq!((status, code(&v).as_str()), (429, "too_many_runs"), "{v}");
    assert_one_deny(&w, "too_many_runs").await;
}

#[tokio::test]
async fn http_task_budget_exceeded_is_audited() {
    let (w, h) = http_world().await;
    sqlx::query("UPDATE task SET nested_calls = 100 WHERE id = $1")
        .bind(w.parent.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let (status, v) = h.start(&w, None).await;
    assert_eq!(
        (status, code(&v).as_str()),
        (429, "task_budget_exceeded"),
        "{v}"
    );
    assert_one_deny(&w, "task_budget_exceeded").await;
}

#[tokio::test]
async fn http_idempotency_key_used_is_audited() {
    let (w, h) = http_world().await;
    let (status, a) = h.start(&w, Some("k")).await;
    assert_eq!(status, 202, "{a}");
    assert!(gateway_denies(&w).await.is_empty());
    sqlx::query("DELETE FROM agent_run WHERE id = $1")
        .bind(a["id"].as_str().unwrap().parse::<Uuid>().unwrap())
        .execute(&w.pool)
        .await
        .unwrap();
    let (status, v) = h.start(&w, Some("k")).await;
    assert_eq!(
        (status, code(&v).as_str()),
        (409, "idempotency_key_used"),
        "{v}"
    );
    assert_one_deny(&w, "idempotency_key_used").await;
}

#[tokio::test]
async fn start_without_a_start_agent_grant_writes_no_deny_row() {
    // alice holds `run_agent` and the profile grant, and NO `kubeclaw/start_agent` grant: the start's tool listing must not ask for it.
    let w = world(vec![]).await;
    assert_eq!(
        count(
            &w.pool,
            "SELECT count(*) FROM authz_audit WHERE verdict = 'deny'"
        )
        .await,
        0
    );
    started(start(&w, request(&w, "scan")).await);
    assert_eq!(
        count(
            &w.pool,
            "SELECT count(*) FROM authz_audit WHERE verdict = 'deny'"
        )
        .await,
        0,
        "no deny row of any kind for a successful capability start"
    );
}

#[tokio::test]
async fn execution_and_resume_of_a_capability_run_audit_no_start_agent_row() {
    // alice has no `kubeclaw/start_agent` grant. Neither the start (above) nor the execution, nor a resume, may ask for it: a capability's
    // run never nests, so its tool listing carries no agent offer and writes no row for one.
    let start_agent_rows =
        "SELECT count(*) FROM authz_audit WHERE resource = 'tool:kubeclaw/start_agent'";
    let w = world_opts(Opts {
        events: vec![call_plain("t1"), reply("held")],
        poll: Some(Duration::from_millis(25)),
        hold_from: 2,
        ..Opts::default()
    })
    .await;
    let id = started(start(&w, request(&w, "scan")).await).run.row.id;
    assert_eq!(count(&w.pool, start_agent_rows).await, 0, "after the start");
    start_runs(&w).await;
    w.gate.wait_entered(2).await;
    assert_eq!(
        count(&w.pool, start_agent_rows).await,
        0,
        "after the execution began"
    );
    let b = peer(
        &w,
        vec![reply("REPORT")],
        FakeCapability::new(vec![], HashMap::new()),
    );
    kill(&w).await;
    b.recover_and_finish().await;
    assert_eq!(run_status(&w.pool, id).await, "completed");
    assert_eq!(
        count(&w.pool, start_agent_rows).await,
        0,
        "after the resume"
    );
}

// ------------------------------------------------------------------------------------------------ Task 13: started_by metric label

/// A world whose alice may start background runs of a profile only this test uses, so the process-global
/// `kubeclaw_agent_runs_total` counts nothing else.
async fn world_with_profile(replies: Vec<&str>, name: &str) -> W {
    let w = world(replies).await;
    let mut unique = general();
    unique.name = name.into();
    agent_profile::put(&w.pool, &unique).await.unwrap();
    grant_both(&w.pool, &w.alice, "chan-1", &format!("agent:{name}")).await;
    w
}

/// Starts a run of `profile` under the world's parent, optionally re-labelled in the database as started by `by` (the run row is
/// what the executor reads), and runs it to its end.
async fn run_labelled(w: &W, profile: &str, by: Option<&str>) {
    let mut req = request(w, "scan");
    req.profile = profile.into();
    let id = started(start(w, req).await).run.row.id;
    if let Some(by) = by {
        sqlx::query("UPDATE agent_run SET started_by = $2, started_via = NULL WHERE id = $1")
            .bind(id)
            .bind(by)
            .execute(&w.pool)
            .await
            .unwrap();
    }
    run_pending(w).await;
    assert_eq!(run_status(&w.pool, id).await, "completed");
}

fn by(profile: &str, started_by: &str) -> u64 {
    kubeclaw_coordinator::turn::agent::run_metrics::runs_total_by(
        profile,
        "background",
        "completed",
        started_by,
    )
}

#[tokio::test]
async fn metrics_started_by_label_for_capability_run() {
    const PROFILE: &str = "metrics_cap_unique";
    let w = world_with_profile(vec!["REPORT: done"], PROFILE).await;
    run_labelled(&w, PROFILE, None).await;
    assert_eq!(
        by(PROFILE, "capability"),
        1,
        "the capability-started run counts under its label"
    );
    assert_eq!(by(PROFILE, "model"), 0);
    assert_eq!(by(PROFILE, "api"), 0);
    let text = kubeclaw_coordinator::turn::agent::run_metrics::render();
    assert!(
        text.contains(&format!(
            "kubeclaw_agent_runs_total{{profile=\"{PROFILE}\",mode=\"background\",status=\"completed\",started_by=\"capability\"}} 1"
        )),
        "{text}"
    );
}

#[tokio::test]
async fn api_and_model_runs_keep_their_labels() {
    const API: &str = "metrics_api_unique";
    const MODEL: &str = "metrics_model_unique";
    let w = world_with_profile(vec!["REPORT: one"], API).await;
    run_labelled(&w, API, Some("api")).await;
    assert_eq!(
        (by(API, "api"), by(API, "model"), by(API, "capability")),
        (1, 0, 0)
    );

    let w = world_with_profile(vec!["REPORT: two"], MODEL).await;
    run_labelled(&w, MODEL, Some("model")).await;
    assert_eq!(
        (
            by(MODEL, "model"),
            by(MODEL, "api"),
            by(MODEL, "capability")
        ),
        (1, 0, 0)
    );
}

// ---------------------------------------------------------------------------------------------------------------------------------
// `pending_approval_id` and the transition-wait (spec approvals 5.10)

/// Puts the run in `status`; `waiting` also stores a parked call naming `approval` (a fake id: the view reads only the run row).
async fn set_parked(w: &W, id: Uuid, status: &str, approval: Option<Uuid>) {
    let parked = approval.map(|a| json!({"approval_id": a.to_string()}));
    sqlx::query("UPDATE agent_run SET status = $2, parked_call = $3 WHERE id = $1")
        .bind(id)
        .bind(status)
        .bind(parked)
        .execute(&w.pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn start_answer_carries_pending_approval_id_null() {
    let (w, h) = http_world().await;
    let (status, _, v) = call_post(&h, &h.token(&w), &bg_body().to_string()).await;
    assert_eq!(status, 202, "{v}");
    assert!(
        v.get("pending_approval_id").is_some_and(|x| x.is_null()),
        "{v}"
    );
}

#[tokio::test]
async fn get_and_list_show_the_id_while_waiting_and_null_after() {
    let (w, h) = http_world().await;
    let id = child(&w, "scan").await;
    let a = Uuid::new_v4();
    set_parked(&w, id, "waiting", Some(a)).await;
    let (_, _, v) = get_run(&w, &h, &run_path(id)).await;
    assert_eq!(v["status"], "waiting", "{v}");
    assert_eq!(v["pending_approval_id"], json!(a), "{v}");
    assert!(
        v.get("parked_call").is_none() && !v.to_string().contains("arguments"),
        "{v}"
    );
    let (_, _, list) = get_run(&w, &h, "/v1/agent-runs").await;
    assert_eq!(list["items"][0]["pending_approval_id"], json!(a), "{list}");
    set_parked(&w, id, "running", Some(a)).await;
    let (_, _, v) = get_run(&w, &h, &run_path(id)).await;
    assert!(v["pending_approval_id"].is_null(), "{v}");
    let (_, _, list) = get_run(&w, &h, "/v1/agent-runs").await;
    assert!(list["items"][0]["pending_approval_id"].is_null(), "{list}");
}

#[tokio::test]
async fn run_view_progress_is_null_without_a_note() {
    let (w, h) = http_world().await;
    let (status, _, started) = call_post(&h, &h.token(&w), &bg_body().to_string()).await;
    assert_eq!(status, 202, "{started}");
    assert!(
        started.get("progress").is_some_and(|x| x.is_null()),
        "{started}"
    );
    let id = child(&w, "scan").await;
    let (_, _, v) = get_run(&w, &h, &run_path(id)).await;
    assert!(v.get("progress").is_some_and(|x| x.is_null()), "{v}");
    let (_, _, list) = get_run(&w, &h, "/v1/agent-runs").await;
    assert!(
        list["items"][0]
            .get("progress")
            .is_some_and(|x| x.is_null()),
        "{list}"
    );
}

#[tokio::test]
async fn run_view_shows_the_runs_task_note_on_get_and_list() {
    let (w, h) = http_world().await;
    let id = child(&w, "scan").await;
    let recorded = kubeclaw_store::task::set_run_progress_note(&w.pool, id, "echo: 2 of 5")
        .await
        .unwrap();
    assert_eq!(recorded, kubeclaw_store::task::RunProgress::Recorded);
    let (_, _, v) = get_run(&w, &h, &run_path(id)).await;
    assert_eq!(v["progress"]["note"], "echo: 2 of 5", "{v}");
    let at = v["progress"]["at"].as_str().expect("at is a string");
    assert!(chrono::DateTime::parse_from_rfc3339(at).is_ok(), "{v}");
    assert_eq!(
        v["progress"].as_object().map(|o| o.len()),
        Some(2),
        "only note and at: {v}"
    );
    let (_, _, list) = get_run(&w, &h, "/v1/agent-runs").await;
    assert_eq!(list["items"][0]["progress"], v["progress"], "{list}");
}

#[tokio::test]
async fn wait_started_on_running_returns_when_the_run_parks() {
    let (w, h) = http_world().await;
    let id = child(&w, "scan").await;
    set_parked(&w, id, "running", None).await;
    let a = Uuid::new_v4();
    let open = spawn_get(&h, h.token(&w), format!("{}?wait=15", run_path(id)));
    wait_waiters(&h, 1).await;
    set_parked(&w, id, "waiting", Some(a)).await;
    let ((status, _, v), took) = open.await.unwrap();
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["status"], "waiting", "{v}");
    assert_eq!(v["pending_approval_id"], json!(a), "{v}");
    assert!(
        took < Duration::from_secs(8),
        "returned on the park: {took:?}"
    );
}

#[tokio::test]
async fn wait_started_on_waiting_blocks_until_it_changes_or_times_out() {
    let (w, h) = http_world().await;
    let id = child(&w, "scan").await;
    set_parked(&w, id, "waiting", Some(Uuid::new_v4())).await;
    let started = std::time::Instant::now();
    let (status, _, v) = get_run(&w, &h, &format!("{}?wait=2", run_path(id))).await;
    let took = started.elapsed();
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["status"], "waiting", "{v}");
    assert!(
        took >= Duration::from_millis(1900),
        "never earlier: {took:?}"
    );
}

#[tokio::test]
async fn wait_started_on_waiting_returns_when_it_parks_again() {
    let (w, h) = http_world().await;
    let id = child(&w, "scan").await;
    set_parked(&w, id, "waiting", Some(Uuid::new_v4())).await;
    let second = Uuid::new_v4();
    let open = spawn_get(&h, h.token(&w), format!("{}?wait=20", run_path(id)));
    wait_waiters(&h, 1).await;
    set_parked(&w, id, "running", None).await;
    tokio::time::sleep(Duration::from_millis(2500)).await;
    set_parked(&w, id, "waiting", Some(second)).await;
    let ((status, _, v), took) = open.await.unwrap();
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["pending_approval_id"], json!(second), "{v}");
    assert!(
        took >= Duration::from_millis(2400) && took < Duration::from_secs(12),
        "returned on the second park, not at the deadline: {took:?}"
    );
}

#[tokio::test]
async fn a_park_decided_inside_one_poll_is_missed_by_the_wait_and_get_shows_the_truth() {
    let (w, h) = http_world().await;
    let id = child(&w, "scan").await;
    let first = Uuid::new_v4();
    set_parked(&w, id, "waiting", Some(first)).await;
    let open = spawn_get(&h, h.token(&w), format!("{}?wait=3", run_path(id)));
    wait_waiters(&h, 1).await;
    // waiting -> running -> waiting between two polls: the wait sees `waiting` both times and does not return early.
    let second = Uuid::new_v4();
    // One statement: no poll can observe the intermediate `running`.
    sqlx::query("UPDATE agent_run SET status = 'waiting', parked_call = $2 WHERE id = $1")
        .bind(id)
        .bind(json!({"approval_id": second.to_string()}))
        .execute(&w.pool)
        .await
        .unwrap();
    let ((status, _, v), took) = open.await.unwrap();
    assert_eq!(status, 200, "{v}");
    assert!(took >= Duration::from_millis(2900), "the miss: {took:?}");
    assert_eq!(
        v["pending_approval_id"],
        json!(second),
        "the view is the truth: {v}"
    );
}

#[tokio::test]
async fn the_waiter_permit_is_released_on_the_early_return() {
    let (w, h) = http_world().await;
    let id = child(&w, "scan").await;
    set_parked(&w, id, "running", None).await;
    let open = spawn_get(&h, h.token(&w), format!("{}?wait=15", run_path(id)));
    wait_waiters(&h, 1).await;
    set_parked(&w, id, "waiting", Some(Uuid::new_v4())).await;
    let ((status, _, _), _) = open.await.unwrap();
    assert_eq!(status, 200);
    assert_eq!(h.state.agent_run_waiters_open(), 0);
}

// ------------------------------------------------------------------------------------------------ nested Task tokens

/// The Task token `mint_child` makes for a callee capability: the caller's task, `sub` and mode at depth 2, the callee's `via`.
fn nested_task_token(w: &W, h: &Http, callee: &str) -> String {
    let own = DelegationClaims {
        tree: None,
        cid: None,
        agent_run: None,
        guard_hops: None,
        sub: w.parent.principal.0.to_string(),
        via: format!("capability:{callee}"),
        mode: DelegationMode::Task,
        turn_id: None,
        channel_instance: Some(w.parent.channel_instance.clone()),
        conversation_ref: Some(w.parent.conversation_ref.clone()),
        depth: 2,
        epoch: Some(0),
        task_id: Some(w.parent.id.0.to_string()),
        scope: kubeclaw_broker::ScopeClaim::Unscoped,
    };
    h.ring
        .mint_delegation(&own, Duration::from_secs(120))
        .unwrap()
}

async fn run_snapshot(w: &W) -> Vec<(Uuid, String, i32)> {
    sqlx::query_as("SELECT id, status, execution FROM agent_run ORDER BY id")
        .fetch_all(&w.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn nested_task_token_of_another_capability_is_wrong_kind_everywhere() {
    let (w, h) = http_world().await;
    let id = child(&w, "scan").await;
    // The callee is a real capability that may start `general` runs, so without the guard its start would go on to 202.
    common::seed_capability(&w.pool, "other", "http://other:8080/mcp", &[]).await;
    sqlx::query("UPDATE capability_manifest SET uses = $1 WHERE name = 'other'")
        .bind(json!({"tasks": true, "agents": ["general"]}))
        .execute(&w.pool)
        .await
        .unwrap();
    grant_both(&w.pool, &w.parent.principal, "chan-1", "agent:general").await;
    bucket(&w, "agent_run", 5).await;
    bucket(&w, "task_create", 5).await;
    let nested = nested_task_token(&w, &h, "other");
    let before = (
        run_snapshot(&w).await,
        task_state(&w, id).await,
        agent_tasks(&w.pool).await,
    );
    let denies_before = denies(&w).await.len();
    let (status, v) = h.post(&nested, None, &bg_body()).await;
    assert_eq!(
        (status, code(&v).as_str()),
        (403, "wrong_kind"),
        "start: {v}"
    );
    for (method, path) in [
        ("GET", run_path(id)),
        ("GET", format!("{}?wait=1", run_path(id))),
        ("GET", "/v1/agent-runs".to_string()),
        ("POST", format!("{}/cancel", run_path(id))),
    ] {
        let (status, _, v) = call(&h, method, &path, &nested, None).await;
        assert_eq!(
            (status, code(&v).as_str()),
            (403, "wrong_kind"),
            "{method} {path}: {v}"
        );
    }
    let after = (
        run_snapshot(&w).await,
        task_state(&w, id).await,
        agent_tasks(&w.pool).await,
    );
    assert_eq!(before, after, "no run, task or count changed");
    assert_eq!(tokens(&w, "agent_run").await, 5.0, "no quota spent");
    assert_eq!(tokens(&w, "task_create").await, 5.0, "no quota spent");
    assert_eq!(
        denies(&w).await.len(),
        denies_before + 5,
        "each refusal is audited"
    );
    // The twin: the capability's own depth-1 token still reads, lists, cancels and starts.
    let (status, _, v) = get_run(&w, &h, &run_path(id)).await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(
        call(&h, "GET", "/v1/agent-runs", &h.token(&w), None)
            .await
            .0,
        200
    );
    assert_eq!(h.start(&w, None).await.0, 202);
}

// ------------------------------------------------------------------------------------------------ duplicate claim hand-back

#[tokio::test]
async fn a_claim_arriving_while_the_run_is_still_registered_is_handed_back_and_run_next_pass() {
    let w = world(vec!["done"]).await;
    let id = child(&w, "scan").await;
    // The old execution still holds the task's in-flight slot (a self-refused park whose `execute` has not returned).
    let held = w
        .deps
        .background
        .register_agent(TaskId(id))
        .expect("the slot is free");
    start_runs(&w).await;
    eventually("the duplicate claim is handed back", || async {
        let row: (String, Option<Uuid>, bool) = sqlx::query_as(
            "SELECT status, owner_instance, lease_until IS NULL FROM agent_run WHERE id = $1",
        )
        .bind(id)
        .fetch_one(&w.pool)
        .await
        .unwrap();
        row == ("pending".to_string(), None, true)
    })
    .await;
    // The old execution ends; the next pass takes the row and it runs to its end.
    drop(held);
    run_pending(&w).await;
    assert_eq!(run_status(&w.pool, id).await, "completed");
}

// ------------------------------------------------------------------------------------------------ refuse before spending quota

async fn audit_rows(w: &W) -> i64 {
    count(&w.pool, "SELECT count(*) FROM authz_audit").await
}

/// The user's quota state and the audit row count: what a refusal that is decided from the parent alone must leave untouched.
async fn spend_snapshot(w: &W) -> (f64, f64, i64) {
    (
        tokens(w, "agent_run").await,
        tokens(w, "task_create").await,
        audit_rows(w).await,
    )
}

#[tokio::test]
async fn parent_refusals_spend_no_quota_and_write_no_audit_row() {
    let limits = AgentRunLimits {
        max_per_task: 1,
        ..AgentRunLimits::default()
    };
    let w = world_with(vec![], Some(limits)).await;
    bucket(&w, "agent_run", 5).await;
    bucket(&w, "task_create", 5).await;
    started(start(&w, request(&w, "one")).await);
    let before = spend_snapshot(&w).await;
    assert_eq!(before.0, 4.0, "the first start spent its tokens");

    // The per-task cap.
    let outcome = start(&w, request(&w, "two")).await;
    assert!(
        matches!(outcome, BackgroundRunOutcome::TooManyRuns),
        "{outcome:?}"
    );
    assert_eq!(spend_snapshot(&w).await, before, "too_many_runs");

    // The nested-call budget of the parent is used up.
    let mut spent = request(&w, "three");
    spent.max_nested_calls = 1;
    let outcome = start(&w, spent).await;
    assert!(
        matches!(outcome, BackgroundRunOutcome::TooManyRuns),
        "the cap is read first, as the transaction does: {outcome:?}"
    );
    let running: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM task WHERE parent_task_id = $1")
        .bind(w.parent.id.0)
        .fetch_all(&w.pool)
        .await
        .unwrap();
    for id in running {
        task::cancel_task_labelled(
            &w.pool,
            TaskId(id),
            w.alice,
            "capability:echo",
            "capability:echo",
        )
        .await
        .unwrap();
    }
    let before = spend_snapshot(&w).await;
    let mut spent = request(&w, "three");
    spent.max_nested_calls = 1;
    let outcome = start(&w, spent).await;
    assert!(
        matches!(outcome, BackgroundRunOutcome::TaskBudget),
        "{outcome:?}"
    );
    assert_eq!(spend_snapshot(&w).await, before, "task_budget_exceeded");

    // The deadline floor.
    sqlx::query("UPDATE task SET deadline_at = now() + interval '29 seconds' WHERE id = $1")
        .bind(w.parent.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let outcome = start(&w, request(&w, "four")).await;
    assert!(
        matches!(outcome, BackgroundRunOutcome::DeadlineTooClose),
        "{outcome:?}"
    );
    assert_eq!(spend_snapshot(&w).await, before, "task_deadline_too_close");

    // The parent has ended.
    task::cancel_task_labelled(
        &w.pool,
        w.parent.id,
        w.alice,
        "capability:echo",
        "capability:echo",
    )
    .await
    .unwrap();
    let before = spend_snapshot(&w).await;
    let outcome = start(&w, request(&w, "five")).await;
    assert!(
        matches!(outcome, BackgroundRunOutcome::ParentNotRunning),
        "{outcome:?}"
    );
    assert_eq!(spend_snapshot(&w).await, before, "task_not_running");
}

#[tokio::test]
async fn too_many_runs_carries_retry_after_five() {
    let limits = AgentRunLimits {
        max_per_task: 1,
        ..AgentRunLimits::default()
    };
    let w = world_with(vec![], Some(limits)).await;
    let h = serve(&w, |s| s, true).await;
    assert_eq!(h.start(&w, None).await.0, 202);
    let resp = h.start_raw(&w, None).await;
    assert_eq!(resp.status().as_u16(), 429);
    assert_eq!(
        resp.headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok()),
        Some("5")
    );
}

// ------------------------------------------------------------------------------------------------ chain depth

async fn set_parent_depth(w: &W, depth: i32) {
    sqlx::query("UPDATE task SET chain_depth = $2 WHERE id = $1")
        .bind(w.parent.id.0)
        .bind(depth)
        .execute(&w.pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_child_inherits_the_chain_depth_of_its_parent_at_the_limit() {
    // The default limit is 3: a parent created by a turn of depth 3 may still start a run, and the run and its task carry that depth.
    let w = world(vec![]).await;
    set_parent_depth(&w, 3).await;
    let run = started(start(&w, request(&w, "scan")).await);
    let (task_depth, run_depth): (i32, i32) = sqlx::query_as(
        "SELECT t.chain_depth, r.chain_depth FROM task t JOIN agent_run r ON r.task_id = t.id WHERE t.id = $1",
    )
    .bind(run.run.row.id)
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!((task_depth, run_depth), (3, 3));
}

#[tokio::test]
async fn a_parent_past_the_chain_limit_starts_nothing_and_spends_nothing() {
    let w = world(vec![]).await;
    bucket(&w, "agent_run", 5).await;
    bucket(&w, "task_create", 5).await;
    set_parent_depth(&w, 4).await;
    let before = spend_snapshot(&w).await;
    let outcome = start(&w, request(&w, "scan")).await;
    let BackgroundRunOutcome::NotAvailable { text, .. } = outcome else {
        panic!("{outcome:?}")
    };
    assert_eq!(text, "follow-up chain limit reached");
    assert_eq!(spend_snapshot(&w).await, before);
    assert_eq!(
        (agent_tasks(&w.pool).await, parent_nested_calls(&w).await),
        (0, 0)
    );
}

// ------------------------------------------------------------------------------------------------ the budget root of a run

fn measured_reply(text: &str) -> Vec<StreamEvent> {
    let mut events = vec![StreamEvent::usage(10, Some(5))];
    events.extend(reply(text));
    events
}

async fn spent_tokens(w: &W) -> i64 {
    sqlx::query_scalar("SELECT spent_tokens FROM task WHERE id = $1")
        .bind(w.parent.id.0)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_capability_started_run_under_a_budgeted_parent_has_the_root_and_one_without_has_none() {
    for budgeted in [true, false] {
        let w = world_opts(Opts {
            events: vec![measured_reply("REPORT")],
            ..Opts::default()
        })
        .await;
        if budgeted {
            sqlx::query("UPDATE task SET budget_tokens = 1000000 WHERE id = $1")
                .bind(w.parent.id.0)
                .execute(&w.pool)
                .await
                .unwrap();
        }
        let id = child(&w, "scan").await;
        run_pending(&w).await;
        let status: String = sqlx::query_scalar("SELECT status FROM agent_run WHERE id = $1")
            .bind(id)
            .fetch_one(&w.pool)
            .await
            .unwrap();
        assert_eq!(status, "completed");
        // The run's model call is counted on the parent: its context carries the parent as the root of the tree.
        assert_eq!(spent_tokens(&w).await, if budgeted { 15 } else { 0 });
    }
}

// ------------------------------------------------------------------------------------------------ scoped runs: exact capability names

fn scope_body() -> kubeclaw_broker::TargetScope {
    kubeclaw_broker::TargetScope::parse(&json!({"targets": [{"host": "api.example.test"}]}))
        .unwrap()
}

/// A world whose `general` profile selects with `*` and whose `rag` capability offers one tool, `rag__search`.
async fn scoped_world() -> W {
    scoped_world_with(Opts::default()).await
}

async fn scoped_world_with(opts: Opts) -> W {
    let w = world_opts(Opts {
        cap: Some(FakeCapability::new(
            vec![common::tool("search")],
            HashMap::new(),
        )),
        ..opts
    })
    .await;
    common::seed_capability(&w.pool, "rag", "http://rag.test/mcp", &[]).await;
    grant_both(&w.pool, &w.alice, "chan-1", "capability:rag").await;
    w
}

#[tokio::test]
async fn a_start_that_sets_the_scope_is_scoped_at_admission() {
    let w = scoped_world().await;
    let open = started(start(&w, request(&w, "unscoped")).await);
    let stored = open.run.row.effective_tools.to_string();
    assert!(
        stored.contains("rag__search") && stored.contains("plain"),
        "positive control, the unscoped start keeps the capability tool: {stored}"
    );
    let w = scoped_world().await;
    let mut req = request(&w, "scoped");
    req.target_scope = Some(scope_body());
    let run = started(start(&w, req).await);
    let stored = run.run.row.effective_tools.to_string();
    assert!(
        !stored.contains("rag__search"),
        "`*` selects no capability tool under a scope: {stored}"
    );
    assert!(
        stored.contains("plain"),
        "registry tools are untouched: {stored}"
    );
}

#[tokio::test]
async fn a_start_under_a_scoped_parent_is_scoped_at_admission() {
    let w = scoped_world().await;
    let mut first = request(&w, "sets the scope");
    first.target_scope = Some(scope_body());
    started(start(&w, first).await);
    // The second start sends no scope: the parent's stored one applies.
    let second = started(start(&w, request(&w, "inherits")).await);
    let stored = second.run.row.effective_tools.to_string();
    assert!(
        !stored.contains("rag__search"),
        "the parent's scope scopes the run: {stored}"
    );
    assert!(stored.contains("plain"), "{stored}");
}

#[tokio::test]
async fn a_scoped_run_that_names_the_tool_keeps_it() {
    for scoped in [true, false] {
        let w = scoped_world().await;
        let mut p = general();
        p.name = "named".into();
        p.tools = vec!["rag__search".into()];
        agent_profile::put(&w.pool, &p).await.unwrap();
        grant_both(&w.pool, &w.alice, "chan-1", "agent:named").await;
        let mut req = request(&w, "t");
        req.profile = "named".into();
        req.target_scope = scoped.then(scope_body);
        let stored = started(start(&w, req).await).run.row.effective_tools;
        assert_eq!(stored, json!(["rag__search"]), "scoped {scoped}");
    }
}

/// The tool names of the model request number `n`.
fn offered(w: &W, n: usize) -> Vec<String> {
    w.llm.requests()[n]
        .tools
        .iter()
        .map(|t| t.name.clone())
        .collect()
}

#[tokio::test]
async fn a_scoped_run_is_offered_only_exact_capability_names() {
    // The same answer with the per-task gate on and off: the rule follows the task row, never the gate.
    for gate in [true, false] {
        let w = scoped_world_with(Opts {
            events: vec![reply("REPORT")],
            task_network_policies: Some(kubeclaw_coordinator::turn::control::TaskNetworkPolicies {
                enabled: gate,
                deny: vec![],
                allow: vec![],
            }),
            ..Opts::default()
        })
        .await;
        let mut req = request(&w, "scan");
        req.target_scope = Some(scope_body());
        let run = started(start(&w, req).await);
        assert!(
            !run.run
                .row
                .effective_tools
                .to_string()
                .contains("rag__search"),
            "gate {gate}"
        );
        run_pending(&w).await;
        let seen = offered(&w, 0);
        assert!(
            seen.contains(&"plain".to_string()),
            "gate {gate}: positive control {seen:?}"
        );
        assert!(
            !seen.contains(&"rag__search".to_string()),
            "gate {gate}: {seen:?}"
        );
    }
    // The unscoped twin is offered the capability tool.
    let w = scoped_world_with(Opts {
        events: vec![reply("REPORT")],
        ..Opts::default()
    })
    .await;
    started(start(&w, request(&w, "scan")).await);
    run_pending(&w).await;
    assert!(offered(&w, 0).contains(&"rag__search".to_string()));
}

/// Plants `rag__search` in the stored list of the only run (as a list stored before the rule would hold it) and runs it.
async fn restart_with_planted_tool(w: &W, id: Uuid) -> Vec<String> {
    sqlx::query("UPDATE agent_run SET effective_tools = '[\"plain\", \"rag__search\"]'::jsonb WHERE id = $1")
        .bind(id)
        .execute(&w.pool)
        .await
        .unwrap();
    run_pending(w).await;
    offered(w, 0)
}

#[tokio::test]
async fn a_restart_narrows_a_scoped_run() {
    let w = scoped_world_with(Opts {
        events: vec![reply("REPORT")],
        ..Opts::default()
    })
    .await;
    let mut req = request(&w, "scan");
    req.target_scope = Some(scope_body());
    let id = started(start(&w, req).await).run.row.id;
    let seen = restart_with_planted_tool(&w, id).await;
    assert!(
        seen.contains(&"plain".to_string()) && !seen.contains(&"rag__search".to_string()),
        "{seen:?}"
    );
    // The unscoped row with the same stored list keeps the tool.
    let w = scoped_world_with(Opts {
        events: vec![reply("REPORT")],
        ..Opts::default()
    })
    .await;
    let id = started(start(&w, request(&w, "scan")).await).run.row.id;
    let seen = restart_with_planted_tool(&w, id).await;
    assert!(seen.contains(&"rag__search".to_string()), "{seen:?}");
}

#[tokio::test]
async fn a_failed_scope_lookup_at_restart_counts_as_scoped() {
    let w = scoped_world_with(Opts {
        events: vec![reply("REPORT")],
        ..Opts::default()
    })
    .await;
    let mut req = request(&w, "scan");
    req.target_scope = Some(scope_body());
    let id = started(start(&w, req).await).run.row.id;
    // The stored scope stops parsing (the trigger is off only to plant it).
    sqlx::query("ALTER TABLE task DISABLE TRIGGER task_target_scope_immutable")
        .execute(&w.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE task SET target_scope = '{\"targets\": [{\"host\": \"not a host\"}]}'::jsonb WHERE target_scope IS NOT NULL")
        .execute(&w.pool)
        .await
        .unwrap();
    let seen = restart_with_planted_tool(&w, id).await;
    assert!(
        seen.contains(&"plain".to_string()),
        "the run still ran: {seen:?}"
    );
    assert!(!seen.contains(&"rag__search".to_string()), "{seen:?}");
}

/// A model-started background run (the only kind that nests) that names `rag__search` exactly, and whose first model answer starts a nested foreground run; returns
/// the tools the nested `*` run's first model request was offered.
async fn nested_world(scoped: bool) -> (W, Uuid) {
    let w = scoped_world_with(Opts {
        events: vec![
            common::tool_call(
                "call-nested",
                "kubeclaw/run_agent",
                json!({"profile": "general", "task": "inner"}),
            ),
            reply("inner done"),
            reply("REPORT"),
        ],
        limits: Some(kubeclaw_coordinator::turn::control::AgentRunLimits {
            max_run_depth: 2,
            ..Default::default()
        }),
        ..Opts::default()
    })
    .await;
    bucket(&w, "agent_run", 5).await;
    let mut outer = general();
    outer.name = "outer".into();
    outer.tools = vec![
        "*".into(),
        "kubeclaw/run_agent".into(),
        "rag__search".into(),
    ];
    agent_profile::put(&w.pool, &outer).await.unwrap();
    grant_both(&w.pool, &w.alice, "chan-1", "agent:outer").await;
    let mut req = request(&w, "outer");
    req.profile = "outer".into();
    req.target_scope = scoped.then(scope_body);
    let id = started(start(&w, req).await).run.row.id;
    // The outer run is relabelled as model-started with `run_agent` in its stored list, as a run the model started would hold.
    sqlx::query("UPDATE agent_run SET started_by = 'model', started_via = NULL, effective_tools = '[\"plain\", \"rag__search\", \"kubeclaw/run_agent\"]'::jsonb WHERE id = $1")
        .bind(id)
        .execute(&w.pool)
        .await
        .unwrap();
    (w, id)
}

async fn nested_run_offering(scoped: bool) -> Vec<String> {
    let (w, id) = nested_world(scoped).await;
    run_pending(&w).await;
    assert_eq!(run_status(&w.pool, id).await, "completed");
    assert_eq!(w.llm.requests().len(), 3, "outer, nested, outer again");
    offered(&w, 1)
}

/// The context of a run of `outer`'s task calling a tool in the turn of `root`.
async fn in_run(
    w: &W,
    root: &kubeclaw_coordinator::turn::TurnContext,
    outer: Uuid,
) -> kubeclaw_coordinator::turn::TurnContext {
    let mut c = common::turn_ctx(&w.pool, w.alice, "chan-1", "thread-1").await;
    c.turn_id = root.turn_id.clone();
    c.kind = kubeclaw_coordinator::turn::TurnKind::AgentRun {
        run: outer,
        user_present: false,
        depth: 0,
        nest: true,
        scope_task: Some(outer),
        budget_root: None,
    };
    c
}

#[tokio::test]
async fn a_failed_scope_lookup_at_nested_admission_refuses_the_run() {
    use kubeclaw_coordinator::turn::TurnContext;
    let w = scoped_world().await;
    let mut req = request(&w, "outer");
    req.target_scope = Some(scope_body());
    let outer = started(start(&w, req).await).run.row.id;
    // A model-started call of `run_agent` made by a run of that scoped task.
    let root = common::turn_ctx(&w.pool, w.alice, "chan-1", "thread-1").await;
    let _live = w
        .deps
        .live_turns
        .register(&root.turn_id.0, root.principal, 0, 4)
        .unwrap();
    let listed = kubeclaw_coordinator::turn::tools::visible_tool_list(
        &w.pool,
        w.deps.policy.as_ref(),
        &root,
        &w.deps.builtins,
        w.deps.capabilities.as_ref(),
        w.deps.keyring.as_ref(),
        Duration::from_secs(60),
        &kubeclaw_coordinator::capability::health::CapabilityHealth::disabled(),
    )
    .await
    .unwrap();
    let tool = listed
        .iter()
        .find(|t| t.name == "kubeclaw/run_agent")
        .expect("run_agent is offered");
    let args = json!({"profile": "general", "task": "inner"});
    let admit = |c: TurnContext| {
        let (w, listed, args) = (&w, &listed, &args);
        async move {
            kubeclaw_coordinator::turn::agent::admit(&w.deps, &c, listed, tool, "toolu_x", args)
                .await
        }
    };
    let ok = admit(in_run(&w, &root, outer).await)
        .await
        .unwrap()
        .expect("positive control: a readable scope admits");
    assert!(
        !ok.effective.iter().any(|t| t == "rag__search")
            && ok.effective.iter().any(|t| t == "plain"),
        "scoped: {:?}",
        ok.effective
    );
    // The stored scope stops parsing (the trigger is off only to plant it).
    sqlx::query("ALTER TABLE task DISABLE TRIGGER task_target_scope_immutable")
        .execute(&w.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE task SET target_scope = '{\"targets\": [{\"host\": \"not a host\"}]}'::jsonb WHERE target_scope IS NOT NULL")
        .execute(&w.pool)
        .await
        .unwrap();
    let before = run_snapshot(&w).await;
    assert!(
        admit(in_run(&w, &root, outer).await).await.is_err(),
        "an unreadable scope refuses the admission instead of counting as unscoped"
    );
    assert_eq!(run_snapshot(&w).await, before, "no run row was written");
}

#[tokio::test]
async fn a_nested_run_in_a_scoped_run_inherits_the_rule() {
    let seen = nested_run_offering(false).await;
    assert!(
        seen.contains(&"plain".to_string()) && seen.contains(&"rag__search".to_string()),
        "positive control, unscoped: {seen:?}"
    );
    let seen = nested_run_offering(true).await;
    assert!(seen.contains(&"plain".to_string()), "{seen:?}");
    assert!(
        !seen.contains(&"rag__search".to_string()),
        "a `*` profile in a nested run under a scope offers no capability tool: {seen:?}"
    );
}

/// A world with a `rag` capability offering `rag__search` (named exactly by the profile) and `rag__lookup` (only a `*` selects it), the
/// `echo` capability allowed to call `rag`, and the gateway served over the same state.
async fn bound_world() -> (W, Http) {
    let w = world_opts(Opts {
        cap: Some(FakeCapability::new(
            vec![common::tool("search"), common::tool("lookup")],
            HashMap::new(),
        )),
        events: vec![reply("REPORT")],
        ..Opts::default()
    })
    .await;
    common::seed_capability(&w.pool, "rag", "http://rag.test/mcp", &[]).await;
    grant_both(&w.pool, &w.alice, "chan-1", "capability:rag").await;
    set_uses(
        &w,
        json!({"tasks": true, "agents": ["mixed"], "capabilities": ["rag"]}),
    )
    .await;
    bucket(&w, "tool_invocation", 10).await;
    let mut p = general();
    p.name = "mixed".into();
    p.tools = vec!["*".into(), "rag__search".into()];
    agent_profile::put(&w.pool, &p).await.unwrap();
    grant_both(&w.pool, &w.alice, "chan-1", "agent:mixed").await;
    let cap = w.cap.clone();
    let h = serve(&w, move |s| s.with_capabilities(cap), true).await;
    (w, h)
}

/// A nested `tools/call` of `tool` from run `run`: the status and the body.
async fn nested_call(w: &W, h: &Http, run: Uuid, tool: &str) -> (u16, serde_json::Value) {
    let token = turn_token(w, h, "capability:echo", Some(run)).await;
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": tool, "arguments": {}}});
    let (s, _, v) = call(h, "POST", "/mcp", &token, Some(&body.to_string())).await;
    (s, v)
}

fn rag_calls(w: &W) -> Vec<String> {
    w.cap
        .calls()
        .into_iter()
        .filter(|c| !c.2.is_empty())
        .map(|c| c.2)
        .collect()
}

/// Starts a run of `mixed` (scoped or not), runs it, and returns its stored list and the list its model was offered, both sorted.
async fn bound_run(w: &W, scoped: bool) -> (Uuid, Vec<String>, Vec<String>) {
    let mut req = request(w, "scan");
    req.profile = "mixed".into();
    req.target_scope = scoped.then(scope_body);
    let run = started(start(w, req).await).run.row;
    run_pending(w).await;
    let mut stored: Vec<String> = serde_json::from_value(
        sqlx::query_scalar("SELECT effective_tools FROM agent_run WHERE id = $1")
            .bind(run.id)
            .fetch_one(&w.pool)
            .await
            .unwrap(),
    )
    .unwrap();
    let mut seen = offered(w, 0);
    stored.sort();
    seen.sort();
    (run.id, stored, seen)
}

#[tokio::test]
async fn the_stored_list_bounds_nested_calls() {
    // The control: the same profile in an unscoped run is offered `rag__lookup` and may call it.
    let (w, h) = bound_world().await;
    let (run, stored, seen) = bound_run(&w, false).await;
    assert!(
        stored.contains(&"rag__lookup".to_string()) && stored.contains(&"rag__search".to_string()),
        "control, stored: {stored:?}"
    );
    assert_eq!(seen, stored, "control: the offered list is the stored list");
    let (s, v) = nested_call(&w, &h, run, "rag__lookup").await;
    assert_eq!(s, 200, "control: {v}");
    assert_eq!(rag_calls(&w), ["lookup"], "control: the call was dialled");

    // The scoped run: `*` selects no capability tool, the exact name keeps its one.
    let (w, h) = bound_world().await;
    let (run, stored, seen) = bound_run(&w, true).await;
    assert!(
        stored.contains(&"rag__search".to_string()) && !stored.contains(&"rag__lookup".to_string()),
        "stored: {stored:?}"
    );
    assert_eq!(seen, stored, "the offered list is the stored list");
    let denies = |w: &W| {
        let pool = w.pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM authz_audit WHERE agent_run_id = $1 AND verb = 'invoke' AND verdict = 'deny' AND reason = 'outside_run_scope' AND resource = 'capability:rag'")
                .bind(run)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    let (s, v) = nested_call(&w, &h, run, "rag__lookup").await;
    assert_eq!(s, 403, "{v}");
    assert_eq!(
        v["error"]["message"], "outside_run_scope: the tool is outside this run's tools",
        "{v}"
    );
    assert!(rag_calls(&w).is_empty(), "nothing was dialled");
    assert_eq!(denies(&w).await, 1, "one audit row");
    let (s, v) = nested_call(&w, &h, run, "rag__search").await;
    assert_eq!(s, 200, "the exact-named tool proceeds: {v}");
    assert_eq!(rag_calls(&w), ["search"]);
    assert_eq!(denies(&w).await, 1, "no further refusal");
}

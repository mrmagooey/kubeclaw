//! Background tools with services (spec 5.1): the dispatch grant reaches `start_background` (recorded in `StartRecord.services`),
//! and a per-user service is refused outside a DIRECT turn with no Job and no task row.
mod common;

use common::*;
use kubeclaw_coordinator::config::BackgroundConfig;
use kubeclaw_coordinator::jobs::JobResult;
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::secrets::resolve::{ServiceContext, TurnOrigin};
use kubeclaw_coordinator::task::background::BackgroundJobs;
use kubeclaw_coordinator::{run_turn, FakeCapability, FakeJobRunner, TurnDeps};
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use uuid::Uuid;

const BROKER: &str = "http://broker.test:8443";

struct W {
    pool: sqlx::PgPool,
    _g: kubeclaw_test_support::Guard,
    principal: kubeclaw_store::PrincipalId,
    fake: Arc<FakeJobRunner>,
    llm: Arc<FakeLlm>,
    deps: TurnDeps,
    tmpl: Uuid,
}

async fn world() -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let t = task_world(&pool, json!({"tasks": true}), true).await;
    let tmpl = Uuid::new_v4();
    seed_service(
        &pool,
        &SeedService {
            id: tmpl,
            name: "crm",
            owner: None,
            scope: "per_user",
            status: "active",
            shared_secret: None,
        },
    )
    .await;
    seed_user_secret(&pool, t.principal.0, &tmpl.to_string()).await;
    sqlx::query("INSERT INTO tool_manifest (name, image, description, args_json_schema, credentials, resources, timeout_seconds, needs_workspace, background_deadline_seconds) VALUES ('slow_crm', $1, 'd', '{}'::jsonb, '{crm}', '{}'::jsonb, 30, false, 3600)")
        .bind(format!("registry.example/slow_crm@sha256:{}", "0".repeat(64)))
        .execute(&pool).await.unwrap();
    grant_both(&pool, &t.principal, "chan-1", "tool:slow_crm").await;
    grant_both(&pool, &t.principal, "chan-1", "credential:crm").await;
    let fake = Arc::new(FakeJobRunner::new(HashMap::from([(
        "slow_crm".to_string(),
        JobResult::Ok(json!({"content": [], "isError": false})),
    )])));
    let llm = Arc::new(FakeLlm::scripted(vec![
        vec![
            StreamEvent::ToolCall {
                id: "c1".into(),
                name: "slow_crm".into(),
                arguments: json!({}),
            },
            StreamEvent::End {
                stop_reason: "tool_use".into(),
            },
        ],
        done(),
    ]));
    let mut deps = rich_deps(
        pool.clone(),
        llm.clone(),
        Arc::new(FakeCapability::new(vec![], HashMap::new())),
        Arc::new(RecordingSink::default()),
    );
    deps.jobs = fake.clone();
    deps.background = Arc::new(BackgroundJobs::new(BackgroundConfig::default()));
    deps.services = Arc::new(ServiceContext {
        broker_base_url: BROKER.to_string(),
        ..Default::default()
    });
    W {
        pool,
        _g: g,
        principal: t.principal,
        fake,
        llm,
        deps,
        tmpl,
    }
}

async fn run(w: &W, origin: TurnOrigin) {
    let mut ctx = turn_ctx(&w.pool, w.principal, "chan-1", "bg-conv").await;
    ctx.origin = origin;
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        run_turn(&w.deps, ctx, Some("go".into()), Vec::new()),
    )
    .await
    .expect("run_turn must not hang")
    .expect("run_turn");
}

#[tokio::test]
async fn a_direct_turn_hands_the_grant_to_start_background() {
    let w = world().await;
    run(&w, TurnOrigin::direct()).await;
    let started = w.fake.started();
    assert_eq!(started.len(), 1, "the background Job was started");
    let g = &started[0].services;
    assert_eq!(g.descriptors.len(), 1);
    assert_eq!(g.descriptors[0].id, w.tmpl);
    assert_eq!(g.descriptors[0].owner, Some(w.principal.0));
    assert!(g.descriptors[0].template);
    assert_eq!(g.service_ids, vec!["crm".to_string()]);
    assert_eq!(
        g.envs["KUBECLAW_SERVICE_CRM_URL"],
        format!("{BROKER}/s/{}", w.tmpl)
    );
}

#[tokio::test]
async fn a_turn_that_is_not_direct_starts_no_background_job() {
    let w = world().await;
    run(&w, TurnOrigin::not_direct()).await;
    assert!(w.fake.started().is_empty(), "no Job was started");
    let text = result_text(&w.llm.requests()[1], "c1");
    assert!(text.contains("crm needs a direct conversation"), "{text}");
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM task WHERE source = 'job'")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(rows, 0, "no task row either");
}

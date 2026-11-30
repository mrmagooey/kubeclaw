//! `server::serve` in-process, observed through its listeners and the loop registry. ONE test (one `serve` per process, so the
//! process-global loop registry and the shutting-down flag are unambiguous): it builds a `Wiring` over a real Postgres with port 0
//! for the gateway, metrics, admin and blob listeners, starts `serve`, reads the bound addresses from the `BoundAddrs` watch, runs
//! every S check of docs/specs/2026-11-30-v2-god-module-split.md section 5 in sequence, and shuts down LAST.
//!
//! Limitation (spec section 6, T3a): the published gRPC address is the configured one (tonic's `TcpIncoming` has no accessor), so this
//! test picks a free non-zero port by binding and dropping a listener. A process that grabs the port in between would fail the test.
//!
//! Loop facts are read from `kubeclaw_coordinator::supervise::render` (`kubeclaw_loop_passes_total{loop,result}`,
//! `kubeclaw_loop_running{loop}`). `supervise::watch_shutdown` is deliberately NOT called: `serve` must not depend on it.

mod common;
#[path = "common/server_world.rs"]
mod server_world;

use common::{insert_channel, insert_user, turn_ctx};
use kubeclaw_broker::shutdown::{drain_deadline, Shutdown};
use kubeclaw_broker::Catalog;
use kubeclaw_coordinator::gateway::token_review::FakeTokenReviewer;
use kubeclaw_coordinator::output_rules::{Filtered, Shape};
use kubeclaw_coordinator::server::{serve, BoundAddrs};
use kubeclaw_store::agent_run::{self, NewRun, RunStatus, StartedBy};
use kubeclaw_store::tool_output_rule::{put, Matcher, NewRule};
use serde_json::{json, Value};
use server_world::{config, wiring};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;

const POLL: Duration = Duration::from_millis(100);
/// Generous: the host can be loaded.
const WAIT: Duration = Duration::from_secs(20);
const SECRET: &str = "sk-live-abc123def456";

/// The value of one series of `supervise::render`, `None` when the series is absent.
fn series(name_and_labels: &str) -> Option<f64> {
    let mut text = String::new();
    kubeclaw_coordinator::supervise::render(&mut text);
    text.lines()
        .find_map(|l| l.strip_prefix(name_and_labels))
        .and_then(|rest| rest.trim().parse().ok())
}

fn passes(loop_name: &str) -> f64 {
    series(&format!(
        "kubeclaw_loop_passes_total{{loop=\"{loop_name}\",result=\"ok\"}} "
    ))
    .unwrap_or_else(|| {
        let mut text = String::new();
        kubeclaw_coordinator::supervise::render(&mut text);
        panic!("no pass counter for {loop_name}:\n{text}")
    })
}

fn running(loop_name: &str) -> f64 {
    series(&format!("kubeclaw_loop_running{{loop=\"{loop_name}\"}} ")).unwrap_or(-1.0)
}

/// Polls `f` until it is true or `WAIT` passes.
async fn until(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !f() {
        assert!(Instant::now() < deadline, "timed out waiting for: {what}");
        tokio::time::sleep(POLL).await;
    }
}

async fn status(url: String) -> u16 {
    reqwest::get(url).await.unwrap().status().as_u16()
}

fn free_port() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn serve_binds_runs_the_loops_serves_every_listener_and_drains() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let mut cfg = config();
    cfg.gateway_bind = "127.0.0.1:0".parse().unwrap();
    cfg.metrics_bind = Some("127.0.0.1:0".parse().unwrap());
    cfg.admin_bind = "127.0.0.1:0".parse().unwrap();
    cfg.blob_bind = "127.0.0.1:0".parse().unwrap();
    let grpc_port = free_port();
    cfg.grpc_bind = format!("127.0.0.1:{grpc_port}").parse().unwrap();
    // Row 5: every tick knob at its minimum (1 s). The defaults are 10 s (hook notices), 5 s (task events) and 30 s (the prober).
    cfg.hook_notice_tick_secs = 1;
    cfg.task_event_tick_secs = 1;
    cfg.capability_probe_interval_secs = 1;

    let w = wiring(
        pool.clone(),
        cfg,
        Catalog::default(),
        FakeTokenReviewer::trusting(),
    )
    .await
    .unwrap();
    let output_rules = w.output_rules.clone();
    let instance = w.deps.background.instance_id();

    // Row 2: a running agent run owned by this process, with a lease far in the future.
    let principal = insert_user(&pool, "ann").await;
    insert_channel(&pool, "chan-a").await;
    let conv = turn_ctx(&pool, principal, "chan-a", "thread-1")
        .await
        .conversation
        .0;
    let run = agent_run::insert(
        &pool,
        &NewRun {
            chain_depth: 0,
            started_by: StartedBy::Model,
            started_via: None,
            approval_reachable: false,
            run_depth: 0,
            parent_run_id: None,
            attachments: vec![],
            id: Some(uuid::Uuid::new_v4()),
            profile: "general".into(),
            mode: "foreground".into(),
            principal: principal.0,
            conversation_id: conv,
            channel_instance_id: "chan-a".into(),
            conversation_ref: "thread-1".into(),
            parent_turn_id: "t0".into(),
            parent_tool_use_id: "old".into(),
            task_id: None,
            status: RunStatus::Running,
            profile_snapshot: json!({}),
            effective_tools: json!([]),
            model: None,
            task_text: "old".into(),
        },
        instance,
        Duration::from_secs(3600),
    )
    .await
    .unwrap();
    let lapsed = |pool: sqlx::PgPool| async move {
        sqlx::query_scalar::<_, bool>("SELECT lease_until <= now() FROM agent_run WHERE id = $1")
            .bind(run)
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    assert!(
        !lapsed(pool.clone()).await,
        "before serve the run's lease is live"
    );

    // Row 4 control: before the rule exists nothing is filtered.
    let filtered = |rules: Arc<kubeclaw_coordinator::output_rules::OutputRules>| async move {
        rules
            .apply(Value::String(format!("token {SECRET}")), Shape::Plain, None)
            .await
            .filtered
    };
    assert_eq!(filtered(output_rules.clone()).await, Filtered::None);

    // ---- start serve
    let serving = Arc::new(AtomicBool::new(false));
    let (trigger, shutdown) = Shutdown::channel();
    let (tx, mut rx) = watch::channel(BoundAddrs::default());
    let server = tokio::spawn(serve(w, shutdown, serving.clone(), Some(tx)));
    let bound = tokio::time::timeout(
        WAIT,
        rx.wait_for(|b| {
            b.gateway.is_some()
                && b.metrics.is_some()
                && b.admin.is_some()
                && b.blob.is_some()
                && b.grpc.is_some()
        }),
    )
    .await
    .expect("every listener published its address")
    .unwrap()
    .to_owned();
    let (gateway, metrics, admin, blob) = (
        bound.gateway.unwrap(),
        bound.metrics.unwrap(),
        bound.admin.unwrap(),
        bound.blob.unwrap(),
    );
    assert_ne!(gateway.port(), 0);
    assert_eq!(
        bound.grpc.unwrap().port(),
        grpc_port,
        "the gRPC address is the configured one (documented limitation)"
    );

    // Also tested: `serving` is set once the gateway is bound.
    until("serving set after the gateway bind", || {
        serving.load(Ordering::SeqCst)
    })
    .await;

    // ---- row 5: the tick knobs, checked FIRST so the window is real. With the DEFAULT ticks (10 s, 5 s, 30 s) a 12 s window holds at most
    // 2, 3 and 1 passes, so the gains required (3, 4, 2) can only come from the 1 s configuration.
    let names = ["hook_notice", "task_event_worker", "capability_prober"];
    let want = [3.0, 4.0, 2.0];
    let before = names.map(passes);
    let window = Instant::now() + Duration::from_secs(12);
    loop {
        let gained: Vec<f64> = names
            .iter()
            .zip(before)
            .map(|(n, b)| passes(n) - b)
            .collect();
        if gained.iter().zip(want).all(|(g, w)| *g >= w) {
            break;
        }
        assert!(Instant::now() < window, "in 12 s the passes gained were {gained:?} (hook_notice, task_event_worker, capability_prober), wanted {want:?}");
        tokio::time::sleep(POLL).await;
    }

    // ---- also tested: every listener answers
    assert_eq!(
        status(format!("http://{gateway}/healthz")).await,
        200,
        "gateway"
    );
    assert_eq!(
        status(format!("http://{blob}/healthz")).await,
        200,
        "blob listener /healthz"
    );
    // Admin has no /healthz: any HTTP answer proves the listener serves; an unknown path is the router's 404/401, never a refusal.
    let admin_status = status(format!("http://{admin}/no-such-route")).await;
    assert!(
        (400..500).contains(&admin_status),
        "admin answered {admin_status}"
    );
    {
        use kubeclaw_coordinator::channel::ChannelServiceImpl;
        use tonic::server::NamedService;
        use tonic_health::pb::{
            health_check_response::ServingStatus, health_client::HealthClient, HealthCheckRequest,
        };
        let channel =
            tonic::transport::Endpoint::from_shared(format!("http://127.0.0.1:{grpc_port}"))
                .unwrap()
                .connect()
                .await
                .unwrap();
        let mut client = HealthClient::new(channel);
        for service in [
            String::new(),
            <kubeclaw_proto::channel::channel_service_server::ChannelServiceServer<
                ChannelServiceImpl,
            > as NamedService>::NAME
                .to_string(),
        ] {
            let r = client
                .check(HealthCheckRequest {
                    service: service.clone(),
                })
                .await
                .unwrap()
                .into_inner();
            assert_eq!(
                r.status,
                ServingStatus::Serving as i32,
                "gRPC health {service:?}"
            );
        }
    }

    // ---- row 8 (S): the metrics listener serves /metrics
    let body = reqwest::get(format!("http://{metrics}/metrics"))
        .await
        .unwrap();
    assert_eq!(body.status().as_u16(), 200);
    let body = body.text().await.unwrap();
    assert!(
        body.contains("kubeclaw_loop_running"),
        "the loop registry is on /metrics"
    );
    assert_eq!(
        status(format!("http://{metrics}/healthz")).await,
        404,
        "only /metrics"
    );

    // ---- rows 2, 9, 12 (S): the loops are running and have passed
    for name in [
        "scheduler",
        "background_heartbeat",
        "capability_prober",
        "link_code_pruner",
        "inbound_pruner",
        "approval_pruner",
        "output_rules_refresher",
        "hook_notice",
        "task_event_worker",
    ] {
        until(&format!("loop {name} running"), || running(name) == 1.0).await;
    }
    for name in [
        "background_heartbeat",
        "link_code_pruner",
        "inbound_pruner",
        "scheduler",
    ] {
        until(&format!("loop {name} records a pass"), || {
            passes(name) >= 1.0
        })
        .await;
    }
    assert!(
        !lapsed(pool.clone()).await,
        "the heartbeat keeps the run's lease live while serving"
    );

    // ---- row 4 (S): a rule inserted after serve started is in force after one refresh interval
    put(
        &pool,
        &NewRule {
            name: "key".into(),
            matcher: Matcher {
                kind: "regex".into(),
                value: "sk-live-[a-z0-9]+".into(),
            },
            action: "redact".into(),
            tools: vec!["*".into()],
            label: Some("Key".into()),
            rich: "keep".into(),
            enabled: true,
        },
    )
    .await
    .unwrap();
    let deadline = Instant::now() + WAIT;
    while filtered(output_rules.clone()).await != Filtered::Redacted {
        assert!(
            Instant::now() < deadline,
            "the refresher never applied the new rule"
        );
        tokio::time::sleep(POLL).await;
    }

    // ---- shutdown LAST
    let shut_at = Instant::now();
    trigger.fire();
    let bound_for_drain = drain_deadline() + Duration::from_secs(5) + Duration::from_secs(15);
    let result = tokio::time::timeout(bound_for_drain, server)
        .await
        .expect("serve returns within the drain bound")
        .unwrap();
    result.expect("serve returns Ok after a graceful drain");
    eprintln!(
        "serve returned {:?} after the shutdown signal",
        shut_at.elapsed()
    );

    // Row 2: `shutdown_agents` released this process's lease.
    assert!(
        lapsed(pool.clone()).await,
        "shutdown_agents lapsed the running run's lease"
    );
    // Row 8: the metrics listener stopped with the shutdown.
    until("the metrics port refuses connections", || {
        std::net::TcpStream::connect(metrics).is_err()
    })
    .await;
    assert!(
        std::net::TcpStream::connect(gateway).is_err(),
        "the gateway stopped too"
    );
}

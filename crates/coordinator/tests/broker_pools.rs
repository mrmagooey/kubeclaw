//! The broker's two gateway routes and their permits: the Job registry read takes only the `broker_jobs` pool and the egress report only
//! the `egress` pool, both after a local token check, so a flood without a valid token holds no slot and a full pre-auth pool does not
//! refuse the broker. Driven over HTTP against real Postgres.
mod common;
use common::{gateway_code, insert_user, sa_claims, sa_token};

use kubeclaw_broker::KeyRing;
use kubeclaw_coordinator::gateway::permits::{Pool, PoolConfig, PoolLimits};
use kubeclaw_coordinator::gateway::token_review::FakeTokenReviewer;
use kubeclaw_coordinator::gateway::{router, GatewayConfig, GatewayState};
use kubeclaw_coordinator::turn::live::LiveTurns;
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_store::egress::{register_live_workload, Workload};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

struct Gw {
    addr: std::net::SocketAddr,
    pool: sqlx::PgPool,
    ring: KeyRing,
    state: Arc<GatewayState>,
    _g: kubeclaw_test_support::Guard,
}

async fn world_tweaked(tweak: impl FnOnce(GatewayState) -> GatewayState) -> Gw {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let ring = KeyRing::generate("k1");
    let cfg = GatewayConfig::from_lookup(|_| None).unwrap();
    let state = Arc::new(tweak(
        GatewayState::try_new(
            pool.clone(),
            Arc::new(SqlPolicyEngine::new(pool.clone())),
            Some(ring.clone()),
            Arc::new(LiveTurns::default()),
            cfg,
            "http://127.0.0.1:1",
        )
        .unwrap(),
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(state.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Gw {
        addr,
        pool,
        ring,
        state,
        _g: g,
    }
}

async fn world() -> Gw {
    world_tweaked(|s| s).await
}

struct Got {
    status: u16,
    headers: reqwest::header::HeaderMap,
    text: String,
}

async fn call(gw: &Gw, req: reqwest::RequestBuilder) -> Got {
    let _ = gw;
    let resp = tokio::time::timeout(Duration::from_secs(30), req.send())
        .await
        .expect("no hang")
        .unwrap();
    Got {
        status: resp.status().as_u16(),
        headers: resp.headers().clone(),
        text: resp.text().await.unwrap(),
    }
}

async fn registry(gw: &Gw, path_jid: &str, headers: &[(&str, String)]) -> Got {
    let mut req =
        reqwest::Client::new().get(format!("http://{}/v1/broker/jobs/{path_jid}", gw.addr));
    for (k, v) in headers {
        req = req.header(*k, v);
    }
    call(gw, req).await
}

async fn report(gw: &Gw, headers: &[(&str, String)], body: Vec<u8>) -> Got {
    let mut req = reqwest::Client::new()
        .post(format!("http://{}/v1/egress-events", gw.addr))
        .header("content-type", "application/json");
    for (k, v) in headers {
        req = req.header(*k, v);
    }
    call(gw, req.body(body)).await
}

fn auth(token: &str) -> (&'static str, String) {
    ("authorization", format!("Bearer {token}"))
}

fn report_auth(gw: &Gw) -> (&'static str, String) {
    auth(&gw.ring.mint_egress_report().unwrap())
}

fn batch() -> Vec<u8> {
    let ev = json!({"entry": "web-public", "dest": "a.example:443", "reason": "not_admitted", "workload": null, "principal": null, "turn": null, "at": "2026-12-08T10:13:20Z", "count": 1});
    serde_json::to_vec(&json!({"events": [ev]})).unwrap()
}

async fn register(gw: &Gw) -> Uuid {
    let user = insert_user(&gw.pool, &format!("u{}", Uuid::new_v4().simple())).await;
    let job = Uuid::new_v4();
    register_live_workload(
        &gw.pool,
        &Workload {
            job_id: job,
            principal: user.0,
            turn_id: None,
            call_id: None,
            tool: None,
            task_id: None,
            agent_run_id: None,
        },
    )
    .await
    .unwrap();
    job
}

async fn ask(gw: &Gw, job: Uuid) -> Got {
    let t = gw.ring.mint_job_query(job).unwrap();
    registry(gw, &job.to_string(), &[auth(&t)]).await
}

/// Free permits of every pool the two routes could touch: (pre-auth, broker_jobs, egress, other).
fn free(gw: &Gw) -> (usize, usize, usize, usize) {
    (
        gw.state.pre_auth_available(),
        gw.state.pool_available(Pool::BrokerJobs),
        gw.state.pool_available(Pool::Egress),
        gw.state.pool_available(Pool::Other),
    )
}

/// Holds every permit of `pool`, each under its own per-caller key.
fn fill(gw: &Gw, pool: Pool) -> Vec<Box<dyn std::any::Any + Send>> {
    let mut held = Vec::new();
    for i in 0.. {
        match gw.state.hold_route_permit(pool, &format!("fill{i}")) {
            Some(h) => held.push(h),
            None => break,
        }
    }
    assert_eq!(gw.state.pool_available(pool), 0);
    held
}

/// Holds every pre-auth permit; returns the guards.
fn exhaust_pre_auth(gw: &Gw) -> Vec<Box<dyn std::any::Any + Send>> {
    let mut held = Vec::new();
    while let Some(h) = gw.state.hold_pre_auth_permit() {
        held.push(h);
    }
    assert_eq!(gw.state.pre_auth_available(), 0);
    held
}

#[tokio::test]
async fn the_registry_route_answers_while_pre_auth_is_exhausted() {
    let gw = world().await;
    let job = register(&gw).await;
    let _held = exhaust_pre_auth(&gw);
    let got = ask(&gw, job).await;
    assert_eq!(got.status, 200, "{}", got.text);
    assert_eq!(
        serde_json::from_str::<Value>(&got.text).unwrap()["live"],
        true
    );
}

#[tokio::test]
async fn a_bad_token_to_the_registry_route_takes_no_permit() {
    let gw = world().await;
    let job = register(&gw).await;
    let before = free(&gw);
    let got = registry(&gw, &job.to_string(), &[auth("not-a-token")]).await;
    assert_eq!(got.status, 401, "{}", got.text);
    let got = registry(&gw, &job.to_string(), &[]).await;
    assert_eq!(got.status, 401);
    assert_eq!(free(&gw), before, "no permit is spent or left behind");
    // With every pool the route could use full, a bad token is still a 401 (never a 429): the check comes first.
    let _held = exhaust_pre_auth(&gw);
    let _jobs = fill(&gw, Pool::BrokerJobs);
    let got = registry(&gw, &job.to_string(), &[auth("not-a-token")]).await;
    assert_eq!(got.status, 401, "{}", got.text);
}

#[tokio::test]
async fn a_token_for_another_job_takes_no_permit() {
    let gw = world().await;
    let job = register(&gw).await;
    let other = Uuid::new_v4();
    let before = free(&gw);
    let t = gw.ring.mint_job_query(other).unwrap();
    let got = registry(&gw, &job.to_string(), &[auth(&t)]).await;
    assert_eq!(got.status, 403, "{}", got.text);
    assert_eq!(free(&gw), before);
    let _jobs = fill(&gw, Pool::BrokerJobs);
    let got = registry(&gw, &job.to_string(), &[auth(&t)]).await;
    assert_eq!(got.status, 403, "the binding is checked before the pool");
}

#[tokio::test]
async fn a_full_broker_jobs_pool_is_429_with_retry_after_one() {
    let l = PoolLimits {
        total: 1,
        per_caller: 1,
    };
    let gw = world_tweaked(|s| {
        s.with_pools(PoolConfig {
            broker_jobs: l,
            ..PoolConfig::default()
        })
    })
    .await;
    let job = register(&gw).await;
    assert_eq!(gw.state.pool_available(Pool::BrokerJobs), 1);
    let held = gw
        .state
        .hold_route_permit(Pool::BrokerJobs, "broker")
        .expect("free");
    let got = ask(&gw, job).await;
    assert_eq!(got.status, 429, "{}", got.text);
    assert_eq!(gateway_code(&got.text), "concurrency_cap");
    assert_eq!(got.headers.get("retry-after").unwrap(), "1");
    assert_eq!(got.headers.get("cache-control").unwrap(), "no-store");
    drop(held);
    assert_eq!(ask(&gw, job).await.status, 200, "the permit came back");
    assert_eq!(gw.state.pool_available(Pool::BrokerJobs), 1);
}

#[tokio::test]
async fn the_permit_is_held_for_the_whole_registry_read() {
    let gw = world().await;
    let job = register(&gw).await;
    // An open transaction holding the registry table's exclusive lock keeps the read waiting.
    let mut tx = gw.pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE egress_workload IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await
        .unwrap();
    let t = gw.ring.mint_job_query(job).unwrap();
    let url = format!("http://{}/v1/broker/jobs/{job}", gw.addr);
    let pending = tokio::spawn(async move {
        reqwest::Client::new()
            .get(url)
            .header("authorization", format!("Bearer {t}"))
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while gw.state.pool_available(Pool::BrokerJobs) == 32 {
        assert!(
            std::time::Instant::now() < deadline,
            "the read never took its permit"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(gw.state.pool_available(Pool::BrokerJobs), 31);
    assert_eq!(gw.state.pre_auth_available(), 64, "no pre-auth permit");
    tx.rollback().await.unwrap();
    assert_eq!(pending.await.unwrap(), 200);
    assert_eq!(gw.state.pool_available(Pool::BrokerJobs), 32);
}

#[tokio::test]
async fn a_flood_of_other_routes_cannot_starve_the_registry_route() {
    let gw = world().await;
    let job = register(&gw).await;
    let _pre = exhaust_pre_auth(&gw);
    let mut other = Vec::new();
    for i in 0.. {
        match gw
            .state
            .hold_route_permit(Pool::Other, &format!("flood{i}"))
        {
            Some(h) => other.push(h),
            None => break,
        }
    }
    assert_eq!(gw.state.pool_available(Pool::Other), 0);
    let mut egress = Vec::new();
    for i in 0.. {
        match gw
            .state
            .hold_route_permit(Pool::Egress, &format!("flood{i}"))
        {
            Some(h) => egress.push(h),
            None => break,
        }
    }
    assert_eq!(gw.state.pool_available(Pool::Egress), 0);
    assert_eq!(ask(&gw, job).await.status, 200);
}

#[tokio::test]
async fn a_broker_report_answers_while_pre_auth_is_exhausted() {
    let gw = world().await;
    let _held = exhaust_pre_auth(&gw);
    let got = report(&gw, &[report_auth(&gw)], batch()).await;
    assert_eq!(got.status, 200, "{}", got.text);
    assert_eq!(
        serde_json::from_str::<Value>(&got.text).unwrap()["accepted"],
        1
    );
}

#[tokio::test]
async fn a_broker_report_uses_the_egress_pool_only() {
    let gw = world().await;
    let total = gw.state.pool_available(Pool::Egress);
    let pre = gw.state.pre_auth_available();
    // A body that never completes keeps the request in its body read.
    let mut s = tokio::net::TcpStream::connect(gw.addr).await.unwrap();
    let head = format!(
        "POST /v1/egress-events HTTP/1.1\r\nhost: x\r\ncontent-type: application/json\r\ncontent-length: 1000\r\nauthorization: Bearer {}\r\n\r\n{{",
        gw.ring.mint_egress_report().unwrap()
    );
    s.write_all(head.as_bytes()).await.unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while gw.state.pool_available(Pool::Egress) == total {
        assert!(
            std::time::Instant::now() < deadline,
            "the request never took its egress permit"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(gw.state.pool_available(Pool::Egress), total - 1);
    assert_eq!(gw.state.pre_auth_available(), pre, "no pre-auth permit");
    assert_eq!(gw.state.pool_available(Pool::BrokerJobs), 32);
    drop(s);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while gw.state.pool_available(Pool::Egress) != total {
        assert!(std::time::Instant::now() < deadline, "the permit leaked");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn the_flow_reader_path_still_spends_pre_auth() {
    let reviewer = FakeTokenReviewer::trusting();
    let r = reviewer.clone();
    let gw = world_tweaked(move |s| {
        s.with_token_reviewer(r).with_flow_reader(
            kubeclaw_coordinator::config::parse_flow_reader_service_account(Some(
                "kubeclaw-flow/reader",
            ))
            .unwrap(),
        )
    })
    .await;
    let bearer = auth(&sa_token(sa_claims("kubeclaw-flow", "reader", 600)));
    let _held = exhaust_pre_auth(&gw);
    let got = report(&gw, std::slice::from_ref(&bearer), batch()).await;
    assert_eq!(got.status, 429, "{}", got.text);
    assert_eq!(gateway_code(&got.text), "concurrency_cap");
    assert_eq!(
        reviewer.calls(),
        0,
        "no TokenReview is spent without a slot"
    );
}

#[tokio::test]
async fn a_full_egress_pool_still_refuses_a_broker_report_429() {
    let gw = world().await;
    let mut held = Vec::new();
    while let Some(h) = gw.state.hold_route_permit(Pool::Egress, "egress-report") {
        held.push(h);
    }
    let got = report(&gw, &[report_auth(&gw)], batch()).await;
    assert_eq!(got.status, 429, "{}", got.text);
    assert_eq!(got.headers.get("retry-after").unwrap(), "1");
    drop(held);
    assert_eq!(report(&gw, &[report_auth(&gw)], batch()).await.status, 200);
}

#[tokio::test]
async fn a_bad_report_token_leaves_every_pool_as_it_was() {
    let gw = world().await;
    let before = free(&gw);
    let got = report(&gw, &[auth("not-a-token")], batch()).await;
    assert_eq!(got.status, 401, "{}", got.text);
    assert_eq!(free(&gw), before, "nothing is left behind");
}

#[tokio::test]
async fn the_workload_header_refusal_stays_first_and_takes_no_permit() {
    let gw = world().await;
    let job = register(&gw).await;
    let before = free(&gw);
    let _pre = exhaust_pre_auth(&gw);
    let _jobs = fill(&gw, Pool::BrokerJobs);
    let egress = fill(&gw, Pool::Egress);
    for h in ["x-api-key", "x-kubeclaw-delegation", "x-kubeclaw-token"] {
        let t = gw.ring.mint_job_query(job).unwrap();
        let got = registry(&gw, &job.to_string(), &[auth(&t), (h, "tok".into())]).await;
        assert_eq!(got.status, 403, "registry {h}");
        let got = report(&gw, &[report_auth(&gw), (h, "tok".into())], batch()).await;
        assert_eq!(got.status, 403, "report {h}");
    }
    drop((_pre, _jobs, egress));
    assert_eq!(free(&gw), before);
}

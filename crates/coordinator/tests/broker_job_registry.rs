//! `GET /v1/broker/jobs/:jid`, driven over HTTP against real Postgres: the statuses and bodies of every answer, the token and path
//! refusals, the two-replica case and the pre-auth pool.
mod common;
use common::{gateway_code, insert_user};

use kubeclaw_broker::{BrokerJobQueryClaims, DelegationClaims, DelegationMode, KeyRing};
use kubeclaw_coordinator::gateway::{router, GatewayConfig, GatewayState};
use kubeclaw_coordinator::turn::live::LiveTurns;
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_store::egress::{end_jobs, record_pod, register_live_workload, Workload};
use serde_json::{json, Value};
use sqlx::PgPool;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

struct Gw {
    addr: std::net::SocketAddr,
    pool: PgPool,
    ring: KeyRing,
    _g: kubeclaw_test_support::Guard,
}

fn serve(
    pool: &PgPool,
    ring: &KeyRing,
    tweak: impl FnOnce(GatewayState) -> GatewayState,
) -> std::net::SocketAddr {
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
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let listener = tokio::net::TcpListener::from_std(listener).unwrap();
    let app = router(state);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

async fn world() -> Gw {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let ring = KeyRing::generate("k1");
    let addr = serve(&pool, &ring, |s| s);
    Gw {
        addr,
        pool,
        ring,
        _g: g,
    }
}

struct Got {
    status: u16,
    headers: reqwest::header::HeaderMap,
    text: String,
}
impl Got {
    fn json(&self) -> Value {
        serde_json::from_str(&self.text).unwrap_or(Value::Null)
    }
}

async fn get_at(addr: std::net::SocketAddr, path: &str, headers: &[(&str, String)]) -> Got {
    let mut req = reqwest::Client::new().get(format!("http://{addr}{path}"));
    for (k, v) in headers {
        req = req.header(*k, v);
    }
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

fn auth(token: &str) -> (&'static str, String) {
    ("authorization", format!("Bearer {token}"))
}

/// A query for `job` with a token minted for `job`.
async fn ask(gw: &Gw, job: Uuid) -> Got {
    let t = gw.ring.mint_job_query(job).unwrap();
    get_at(gw.addr, &format!("/v1/broker/jobs/{job}"), &[auth(&t)]).await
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

fn query_claims(jid: &str, typ: &str, aud: &str, iat: i64, exp: i64) -> BrokerJobQueryClaims {
    BrokerJobQueryClaims {
        typ: typ.into(),
        aud: aud.into(),
        jid: jid.into(),
        jti: "j".into(),
        iat,
        exp,
    }
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

#[tokio::test]
async fn route_status_table() {
    let gw = world().await;
    let live = register(&gw).await;
    let addressed = register(&gw).await;
    assert!(
        record_pod(&gw.pool, addressed, "10.1.2.3".parse().unwrap(), "uid-1")
            .await
            .unwrap()
    );
    let ended = register(&gw).await;
    end_jobs(&gw.pool, &[ended]).await.unwrap();
    let unknown = Uuid::new_v4();

    // live, no address yet
    let got = ask(&gw, live).await;
    assert_eq!((got.status, got.json()), (200, json!({"live": true})));
    // live with an address
    let got = ask(&gw, addressed).await;
    assert_eq!(
        (got.status, got.json()),
        (200, json!({"live": true, "pod_ip": "10.1.2.3"}))
    );
    // ended
    let got = ask(&gw, ended).await;
    assert_eq!((got.status, got.json()), (200, json!({"live": false})));
    // not in the registry
    let got = ask(&gw, unknown).await;
    assert_eq!(got.status, 404);
    assert_eq!(got.json()["error"]["type"], "not_found_error");

    // no token, a malformed header, garbage
    let path = format!("/v1/broker/jobs/{live}");
    assert_eq!(get_at(gw.addr, &path, &[]).await.status, 401);
    assert_eq!(
        get_at(gw.addr, &path, &[("authorization", "Basic abc".into())])
            .await
            .status,
        401
    );
    assert_eq!(get_at(gw.addr, &path, &[auth("garbage")]).await.status, 401);

    // a token for another Job
    let other = gw.ring.mint_job_query(addressed).unwrap();
    let got = get_at(gw.addr, &path, &[auth(&other)]).await;
    assert_eq!(got.status, 403);
    assert_eq!(gateway_code(&got.text), "not_permitted");

    // a path that is not canonical, even with a token for the Job it spells
    let token = gw.ring.mint_job_query(live).unwrap();
    for bad in [
        live.to_string().to_uppercase(),
        format!("{{{live}}}"),
        live.simple().to_string(),
        format!("urn:uuid:{live}"),
        live.to_string()[..35].to_string(),
        "job".to_string(),
    ] {
        let got = get_at(gw.addr, &format!("/v1/broker/jobs/{bad}"), &[auth(&token)]).await;
        assert_eq!(got.status, 400, "{bad}");
    }

    // a workload header, with a valid token
    for h in ["x-api-key", "x-kubeclaw-delegation", "x-kubeclaw-token"] {
        let got = get_at(gw.addr, &path, &[auth(&token), (h, "x".into())]).await;
        assert_eq!(got.status, 403, "{h}");
        assert_eq!(gateway_code(&got.text), "not_permitted");
    }

    // methods other than GET
    let resp = reqwest::Client::new()
        .post(format!("http://{}{path}", gw.addr))
        .header("authorization", format!("Bearer {token}"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 405);
}

#[tokio::test]
async fn the_answer_has_only_live_and_pod_ip() {
    let gw = world().await;
    let job = register(&gw).await;
    record_pod(&gw.pool, job, "fd00::1".parse().unwrap(), "uid-1")
        .await
        .unwrap();
    let body = ask(&gw, job).await.json();
    let mut keys: Vec<&str> = body
        .as_object()
        .unwrap()
        .keys()
        .map(|k| k.as_str())
        .collect();
    keys.sort();
    assert_eq!(keys, ["live", "pod_ip"]);
    assert_eq!(body["pod_ip"], "fd00::1");
}

#[tokio::test]
async fn no_store_header() {
    let gw = world().await;
    let job = register(&gw).await;
    let ended = register(&gw).await;
    end_jobs(&gw.pool, &[ended]).await.unwrap();
    let mut answers = vec![
        ask(&gw, job).await,
        ask(&gw, ended).await,
        ask(&gw, Uuid::new_v4()).await,
    ];
    answers.push(get_at(gw.addr, &format!("/v1/broker/jobs/{job}"), &[]).await);
    answers.push(get_at(gw.addr, "/v1/broker/jobs/nope", &[]).await);
    assert_eq!(
        answers.iter().map(|a| a.status).collect::<Vec<_>>(),
        [200, 200, 404, 401, 400]
    );
    for a in answers {
        assert_eq!(a.headers.get("cache-control").unwrap(), "no-store");
    }
}

#[tokio::test]
async fn a_database_error_is_a_500_never_live_false() {
    let gw = world().await;
    let job = register(&gw).await;
    sqlx::query("ALTER TABLE egress_workload RENAME TO egress_workload_gone")
        .execute(&gw.pool)
        .await
        .unwrap();
    let got = ask(&gw, job).await;
    assert_eq!(got.status, 500);
    assert!(!got.text.contains("live"), "{}", got.text);
}

#[tokio::test]
async fn two_gateway_instances_on_one_pool_both_answer_and_neither_forwards() {
    let gw = world().await;
    let second = serve(&gw.pool, &gw.ring, |s| s);
    let job = register(&gw).await;
    record_pod(&gw.pool, job, "10.9.8.7".parse().unwrap(), "uid-1")
        .await
        .unwrap();
    let t = gw.ring.mint_job_query(job).unwrap();
    for addr in [gw.addr, second] {
        let got = get_at(addr, &format!("/v1/broker/jobs/{job}"), &[auth(&t)]).await;
        assert_eq!(
            (got.status, got.json()),
            (200, json!({"live": true, "pod_ip": "10.9.8.7"}))
        );
    }
    // a row ended through the shared pool is seen at once by the replica that did not write it
    end_jobs(&gw.pool, &[job]).await.unwrap();
    let got = get_at(second, &format!("/v1/broker/jobs/{job}"), &[auth(&t)]).await;
    assert_eq!(got.json(), json!({"live": false}));
}

#[tokio::test]
async fn a_token_of_another_typ_audience_or_jid_is_refused() {
    let gw = world().await;
    let job = register(&gw).await;
    let path = format!("/v1/broker/jobs/{job}");
    let id = job.to_string();
    let iat = now_secs();
    let sign = |c: &BrokerJobQueryClaims| gw.ring.sign(c).unwrap();
    assert_eq!(
        get_at(
            gw.addr,
            &path,
            &[auth(&sign(&query_claims(
                &id,
                "broker-job-query",
                "coordinator",
                iat,
                iat + 30
            )))]
        )
        .await
        .status,
        200,
        "positive control"
    );
    let delegation = gw
        .ring
        .mint_delegation(
            &DelegationClaims {
                tree: None,
                cid: Some(DelegationClaims::test_turn_cid()),
                agent_run: None,
                guard_hops: None,
                sub: Uuid::new_v4().to_string(),
                via: "tool:t".into(),
                mode: DelegationMode::Turn,
                turn_id: Some("t".into()),
                channel_instance: Some("chan".into()),
                conversation_ref: Some("conv".into()),
                depth: 1,
                epoch: None,
                task_id: None,
                scope: kubeclaw_broker::ScopeClaim::Unscoped,
            },
            Duration::from_secs(120),
        )
        .unwrap();
    let refused = [
        ("egress-report", gw.ring.mint_egress_report().unwrap()),
        (
            "identity",
            gw.ring
                .mint_identity("p", "chan", "conv", "coordinator", Duration::from_secs(60))
                .unwrap(),
        ),
        (
            "broker",
            gw.ring
                .mint(
                    &id,
                    "p",
                    &[],
                    Duration::from_secs(60),
                    &kubeclaw_broker::ScopeClaim::Unscoped,
                )
                .unwrap(),
        ),
        ("delegation", delegation),
        (
            "wrong typ",
            sign(&query_claims(
                &id,
                "egress-report",
                "coordinator",
                iat,
                iat + 30,
            )),
        ),
        (
            "wrong audience",
            sign(&query_claims(
                &id,
                "broker-job-query",
                "kubeclaw-gateway",
                iat,
                iat + 30,
            )),
        ),
        (
            "upper-case jid",
            sign(&query_claims(
                &id.to_uppercase(),
                "broker-job-query",
                "coordinator",
                iat,
                iat + 30,
            )),
        ),
        (
            "another key",
            KeyRing::generate("k1").mint_job_query(job).unwrap(),
        ),
    ];
    for (name, t) in refused {
        let got = get_at(gw.addr, &path, &[auth(&t)]).await;
        assert_eq!(got.status, 401, "{name}");
    }
    let other = gw.ring.mint_job_query(Uuid::new_v4()).unwrap();
    assert_eq!(get_at(gw.addr, &path, &[auth(&other)]).await.status, 403);
}

#[tokio::test]
async fn the_query_token_expires_after_30_seconds() {
    let gw = world().await;
    let job = register(&gw).await;
    let path = format!("/v1/broker/jobs/{job}");
    let id = job.to_string();
    let now = now_secs();
    let sign = |iat: i64, exp: i64| {
        gw.ring
            .sign(&query_claims(
                &id,
                "broker-job-query",
                "coordinator",
                iat,
                exp,
            ))
            .unwrap()
    };
    // 30 s of life, still running
    assert_eq!(
        get_at(gw.addr, &path, &[auth(&sign(now, now + 30))])
            .await
            .status,
        200
    );
    // minted 31 s ago with 30 s of life
    assert_eq!(
        get_at(gw.addr, &path, &[auth(&sign(now - 31, now - 1))])
            .await
            .status,
        401
    );
    // more than 30 s of life
    assert_eq!(
        get_at(gw.addr, &path, &[auth(&sign(now, now + 31))])
            .await
            .status,
        401
    );
}

#[tokio::test]
async fn a_request_through_the_broker_passthrough_shape_is_refused_403() {
    let gw = world().await;
    let job = register(&gw).await;
    // The passthrough strips the bearer and forwards the workload's own credentials.
    let path = format!("/v1/broker/jobs/{job}");
    for h in ["x-api-key", "x-kubeclaw-delegation", "x-kubeclaw-token"] {
        let got = get_at(gw.addr, &path, &[(h, "tok".into())]).await;
        assert_eq!(got.status, 403, "{h} alone");
    }
}

#[tokio::test]
async fn the_broker_jobs_pool_full_answers_429() {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let ring = KeyRing::generate("k1");
    let none = kubeclaw_coordinator::gateway::permits::PoolLimits {
        total: 0,
        per_caller: 0,
    };
    let addr = serve(&pool, &ring, |s| {
        s.with_pools(kubeclaw_coordinator::gateway::permits::PoolConfig {
            broker_jobs: none,
            ..Default::default()
        })
    });
    let gw = Gw {
        addr,
        pool,
        ring,
        _g: g,
    };
    let got = ask(&gw, Uuid::new_v4()).await;
    assert_eq!(got.status, 429);
    assert_eq!(gateway_code(&got.text), "concurrency_cap");
    assert_eq!(got.headers.get("retry-after").unwrap(), "1");
    assert_eq!(got.headers.get("cache-control").unwrap(), "no-store");
}

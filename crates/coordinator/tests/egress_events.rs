//! `POST /v1/egress-events` (docs/specs/2026-12-09-v2-egress-visibility.md V3-V6), driven over HTTP against real Postgres: the route's
//! authentication and refusals, the body and field caps, aggregation and the per-scope caps, the rate limits, the pool, and the backfill
//! of events that arrived before their `egress_workload` row.
mod common;
use common::{gateway_code, insert_user, sa_claims, sa_token};

use kubeclaw_broker::{DelegationClaims, DelegationMode, KeyRing};
use kubeclaw_coordinator::gateway::exchange::ManualClock;
use kubeclaw_coordinator::gateway::permits::Pool;
use kubeclaw_coordinator::gateway::token_review::{FakeTokenReviewer, ReviewOutcome};
use kubeclaw_coordinator::gateway::{router, GatewayConfig, GatewayState};
use kubeclaw_coordinator::turn::live::LiveTurns;
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_store::egress::{register_live_workload, Workload};
use serde_json::{json, Value};
use sqlx::PgPool;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

struct Gw {
    addr: std::net::SocketAddr,
    pool: PgPool,
    ring: KeyRing,
    state: Arc<GatewayState>,
    clock: ManualClock,
    _g: kubeclaw_test_support::Guard,
}

async fn world_with(env: &'static [(&'static str, &'static str)]) -> Gw {
    world_tweaked(env, |s| s).await
}

async fn world_tweaked(
    env: &'static [(&'static str, &'static str)],
    tweak: impl FnOnce(GatewayState) -> GatewayState,
) -> Gw {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let ring = KeyRing::generate("k1");
    let clock = ManualClock::default();
    let cfg = GatewayConfig::from_lookup(|n| {
        env.iter()
            .find(|(k, _)| *k == n)
            .map(|(_, v)| v.to_string())
    })
    .unwrap();
    let state = Arc::new(tweak(
        GatewayState::try_new(
            pool.clone(),
            Arc::new(SqlPolicyEngine::new(pool.clone())),
            Some(ring.clone()),
            Arc::new(LiveTurns::default()),
            cfg,
            "http://127.0.0.1:1",
        )
        .unwrap()
        .with_egress_clock(clock.clock()),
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
        clock,
        _g: g,
    }
}

async fn world() -> Gw {
    world_with(&[]).await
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
    fn code(&self) -> String {
        gateway_code(&self.text)
    }
}

async fn send(gw: &Gw, headers: &[(&str, String)], body: Vec<u8>) -> Got {
    let mut req = reqwest::Client::new()
        .post(format!("http://{}/v1/egress-events", gw.addr))
        .header("content-type", "application/json");
    for (k, v) in headers {
        req = req.header(*k, v);
    }
    let resp = tokio::time::timeout(Duration::from_secs(30), req.body(body).send())
        .await
        .expect("no hang")
        .unwrap();
    Got {
        status: resp.status().as_u16(),
        headers: resp.headers().clone(),
        text: resp.text().await.unwrap(),
    }
}

fn bearer(gw: &Gw) -> (&'static str, String) {
    (
        "authorization",
        format!("Bearer {}", gw.ring.mint_egress_report().unwrap()),
    )
}

async fn post(gw: &Gw, body: &Value) -> Got {
    send(gw, &[bearer(gw)], serde_json::to_vec(body).unwrap()).await
}

fn ev(dest: &str) -> Value {
    json!({"entry": "web-public", "dest": dest, "reason": "not_admitted", "workload": null, "principal": null, "turn": null, "at": "2026-12-08T10:13:20Z", "count": 1})
}

fn ev_with(
    dest: &str,
    workload: Option<&str>,
    principal: Option<Uuid>,
    turn: Option<&str>,
) -> Value {
    let mut e = ev(dest);
    e["workload"] = json!(workload);
    e["principal"] = json!(principal.map(|p| p.to_string()));
    e["turn"] = json!(turn);
    e
}

/// (scope, entry, dest, reason, count) of every row, ordered.
async fn rows(pool: &PgPool) -> Vec<(String, String, String, String, i64)> {
    sqlx::query_as("SELECT scope, entry, dest, reason, count FROM egress_event ORDER BY scope, entry, dest, reason").fetch_all(pool).await.unwrap()
}

async fn total_count(pool: &PgPool, scope_like: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT COALESCE(SUM(count), 0)::bigint FROM egress_event WHERE scope LIKE $1",
    )
    .bind(scope_like)
    .fetch_one(pool)
    .await
    .unwrap()
}

fn workload(job_id: Uuid, principal: Uuid) -> Workload {
    Workload {
        job_id,
        principal,
        turn_id: Some("turn-w".into()),
        call_id: Some("call-1".into()),
        tool: Some("fetcher".into()),
        task_id: None,
        agent_run_id: None,
    }
}

type Attributed = (
    String,
    String,
    Option<Uuid>,
    Option<Uuid>,
    Option<String>,
    Option<String>,
    Option<String>,
    i64,
);

fn counter(name_with_labels: &str) -> u64 {
    kubeclaw_coordinator::metrics::render_all()
        .lines()
        .find_map(|l| {
            l.strip_prefix(name_with_labels)
                .and_then(|r| r.strip_prefix(' '))
        })
        .map_or(0, |v| v.parse().unwrap())
}

#[tokio::test]
async fn an_egress_report_batch_is_stored_and_aggregated() {
    let gw = world().await;
    let user = insert_user(&gw.pool, "alice").await.0;
    let batch = json!({"events": [
        ev("evil.example.net:443"),
        {"entry": "web-public", "dest": "evil.example.net:443", "reason": "not_admitted", "workload": null, "principal": null, "turn": null, "at": "2026-12-08T10:13:25Z", "count": 2},
        {"entry": "web-public", "dest": "evil.example.net:443", "reason": "deny_list", "at": "2026-12-08T10:13:30Z"},
        ev_with("[2001:db8::1]:443", Some("capability:echo"), Some(user), Some("turn-9")),
        ev_with("db.internal:5432", None, Some(user), None),
    ]});
    let got = post(&gw, &batch).await;
    assert_eq!(got.status, 200, "{}", got.text);
    assert_eq!(got.json()["accepted"], 5);
    assert_eq!(
        rows(&gw.pool).await,
        vec![
            (
                "principal:".to_string() + &user.to_string(),
                "web-public".into(),
                "db.internal:5432".into(),
                "not_admitted".into(),
                1
            ),
            (
                "turn:turn-9".into(),
                "web-public".into(),
                "[2001:db8::1]:443".into(),
                "not_admitted".into(),
                1
            ),
            (
                "unattributed".into(),
                "web-public".into(),
                "evil.example.net:443".into(),
                "deny_list".into(),
                1
            ),
            (
                "unattributed".into(),
                "web-public".into(),
                "evil.example.net:443".into(),
                "not_admitted".into(),
                3
            ),
        ]
    );
    let (first, last): (chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>) =
        sqlx::query_as("SELECT first_seen, last_seen FROM egress_event WHERE reason = 'not_admitted' AND scope = 'unattributed'").fetch_one(&gw.pool).await.unwrap();
    assert_eq!(
        (first.to_rfc3339(), last.to_rfc3339()),
        (
            "2026-12-08T10:13:20+00:00".to_string(),
            "2026-12-08T10:13:25+00:00".to_string()
        )
    );
    let (src, principal, workload_col): (String, Option<Uuid>, Option<String>) = sqlx::query_as(
        "SELECT source, principal, workload FROM egress_event WHERE scope = 'turn:turn-9'",
    )
    .fetch_one(&gw.pool)
    .await
    .unwrap();
    assert_eq!(
        (src.as_str(), principal, workload_col.as_deref()),
        ("broker", Some(user), Some("capability:echo"))
    );
    // A second batch adds to the same rows.
    assert_eq!(
        post(&gw, &json!({"events": [ev("evil.example.net:443")]}))
            .await
            .status,
        200
    );
    assert_eq!(total_count(&gw.pool, "unattributed").await, 5);
}

#[tokio::test]
async fn a_delegation_token_cannot_post_egress_events() {
    let gw = world().await;
    let claims = DelegationClaims {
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
    };
    let delegation = gw
        .ring
        .mint_delegation(&claims, Duration::from_secs(120))
        .unwrap();
    let broker = gw
        .ring
        .mint(
            "w",
            &Uuid::new_v4().to_string(),
            &[],
            Duration::from_secs(120),
            &kubeclaw_broker::ScopeClaim::Unscoped,
        )
        .unwrap();
    let body = serde_json::to_vec(&json!({"events": [ev("a.example:443")]})).unwrap();
    for (what, token) in [
        ("delegation", delegation),
        ("broker", broker),
        ("garbage", "not.a.jwt".to_string()),
    ] {
        let got = send(
            &gw,
            &[("authorization", format!("Bearer {token}"))],
            body.clone(),
        )
        .await;
        assert_eq!(
            (got.status, got.code().as_str()),
            (401, "invalid_token"),
            "{what}: {}",
            got.text
        );
    }
    assert_eq!(send(&gw, &[], body.clone()).await.status, 401, "no token");
    assert_eq!(
        send(&gw, &[("authorization", "Basic abc".into())], body.clone())
            .await
            .status,
        401,
        "not a bearer"
    );
    // And the converse: the egress-report token is no delegation (the gateway's other routes refuse it).
    let egress = gw.ring.mint_egress_report().unwrap();
    let resp = reqwest::Client::new()
        .post(format!("http://{}/mcp", gw.addr))
        .header("x-kubeclaw-delegation", &egress)
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 401);
    assert!(rows(&gw.pool).await.is_empty(), "nothing was stored");
}

#[tokio::test]
async fn the_route_refuses_requests_through_the_gateway_passthrough() {
    let gw = world().await;
    let body = serde_json::to_vec(&json!({"events": [ev("a.example:443")]})).unwrap();
    let (name, authz) = bearer(&gw);
    let egress = authz.trim_start_matches("Bearer ").to_string();
    // The broker's passthrough strips `Authorization` and forwards the workload's own credential headers, so what arrives is a workload
    // credential and no bearer: refused before any token is looked at. A workload cannot smuggle a report token in those headers either.
    for h in ["x-api-key", "x-kubeclaw-delegation", "x-kubeclaw-token"] {
        let got = send(&gw, &[(h, "a-workload-credential".into())], body.clone()).await;
        assert_eq!(
            (got.status, got.code().as_str()),
            (403, "not_permitted"),
            "{h}: {}",
            got.text
        );
        let got = send(&gw, &[(h, egress.clone())], body.clone()).await;
        assert_eq!(got.status, 403, "{h} carrying a report token");
        // Even a valid bearer does not rescue a request that also carries a workload credential.
        let got = send(&gw, &[(name, authz.clone()), (h, "x".into())], body.clone()).await;
        assert_eq!(got.status, 403, "{h} next to a valid bearer");
    }
    assert!(rows(&gw.pool).await.is_empty());
    // The broker's own reporter (a bearer and nothing else) is admitted.
    assert_eq!(send(&gw, &[(name, authz)], body).await.status, 200);
}

#[tokio::test]
async fn body_item_and_field_caps_are_enforced() {
    let gw = world().await;
    let many: Vec<Value> = (0..101).map(|i| ev(&format!("h{i}.example:443"))).collect();
    let got = post(&gw, &json!({"events": many})).await;
    assert_eq!(
        (got.status, got.code().as_str()),
        (400, "invalid_request_error"),
        "101 events: {}",
        got.text
    );
    let hundred: Vec<Value> = (0..100).map(|i| ev(&format!("h{i}.example:443"))).collect();
    assert_eq!(
        post(&gw, &json!({"events": hundred})).await.status,
        200,
        "100 events is the limit"
    );
    // 64 KiB body cap: 413 (the broker drops it; its batches are far smaller).
    let big = format!("{{\"events\": [], \"pad\": \"{}\"}}", "x".repeat(70 * 1024));
    assert_eq!(
        send(&gw, &[bearer(&gw)], big.into_bytes()).await.status,
        413
    );
    // Malformed requests are 400.
    for (what, body) in [
        ("not json", b"nope".to_vec()),
        ("no events", br#"{"other": []}"#.to_vec()),
        ("events not an array", br#"{"events": 3}"#.to_vec()),
        (
            "repeated top-level key",
            br#"{"events": [], "events": []}"#.to_vec(),
        ),
    ] {
        let got = send(&gw, &[bearer(&gw)], body).await;
        assert_eq!(got.status, 400, "{what}: {}", got.text);
    }
    // Field caps skip the event, keep the rest of the batch, and the batch is still accepted.
    let mut long_dest = ev("ok.example:443");
    long_dest["dest"] = json!(format!("{}:443", "a".repeat(252)));
    assert!(long_dest["dest"].as_str().unwrap().len() > 255);
    let mut long_entry = ev("e.example:443");
    long_entry["entry"] = json!("e".repeat(129));
    let mut long_workload = ev("w.example:443");
    long_workload["workload"] = json!("w".repeat(129));
    let mut bad_reason = ev("r.example:443");
    bad_reason["reason"] = json!("because");
    let mut zero = ev("z.example:443");
    zero["count"] = json!(0);
    let mut bad_at = ev("t.example:443");
    bad_at["at"] = json!("yesterday");
    let mut edge = ev("edge.example:443");
    edge["entry"] = json!("e".repeat(128));
    edge["workload"] = json!("w".repeat(128));
    let got = post(&gw, &json!({"events": [long_dest.clone(), long_entry, long_workload, bad_reason, zero, bad_at, edge]})).await;
    assert_eq!(got.status, 200, "{}", got.text);
    assert_eq!(
        (
            got.json()["accepted"].clone(),
            got.json()["invalid"].clone()
        ),
        (json!(1), json!(6))
    );
    let stored: Vec<String> =
        sqlx::query_scalar("SELECT dest FROM egress_event WHERE dest = 'edge.example:443'")
            .fetch_all(&gw.pool)
            .await
            .unwrap();
    assert_eq!(stored.len(), 1, "the event at every cap is stored");
    // A non-empty batch with no valid event is a 400.
    assert_eq!(post(&gw, &json!({"events": [long_dest]})).await.status, 400);
}

#[tokio::test]
async fn dest_with_a_path_or_control_characters_is_refused() {
    let gw = world().await;
    for bad in [
        "host.example:443/path",
        "host.example:443?x=1",
        "https://host.example:443",
        "user@host.example:443",
        "host.example",
        "host.example:0",
        "host.example:99999",
        "host\n.example:443",
        "host.example:44\t3",
        "ho\u{0}st.example:443",
        "host.example :443",
        "host.example:443#f",
        "[::1:443",
    ] {
        let got = post(&gw, &json!({"events": [ev(bad)]})).await;
        assert_eq!(got.status, 400, "{bad:?}: {}", got.text);
    }
    let mut ctrl_entry = ev("host.example:443");
    ctrl_entry["entry"] = json!("web\npublic");
    assert_eq!(
        post(&gw, &json!({"events": [ctrl_entry]})).await.status,
        400
    );
    let mut ctrl_turn = ev("host.example:443");
    ctrl_turn["turn"] = json!("t\u{7}");
    assert_eq!(post(&gw, &json!({"events": [ctrl_turn]})).await.status, 400);
    assert!(
        rows(&gw.pool).await.is_empty(),
        "no refused event was stored"
    );
    for good in ["host.example:443", "10.0.0.1:5432", "[2001:db8::1]:443"] {
        assert_eq!(
            post(&gw, &json!({"events": [ev(good)]})).await.status,
            200,
            "{good}"
        );
    }
}

#[tokio::test]
async fn fifty_distinct_dests_per_job_then_fold() {
    let gw = world().await;
    let user = insert_user(&gw.pool, "alice").await.0;
    let (job, other_job) = (Uuid::new_v4(), Uuid::new_v4());
    register_live_workload(&gw.pool, &workload(job, user))
        .await
        .unwrap();
    register_live_workload(&gw.pool, &workload(other_job, user))
        .await
        .unwrap();
    let job_s = job.to_string();
    for chunk in 0..3 {
        gw.clock.advance(Duration::from_secs(5));
        let events: Vec<Value> = (chunk * 40..chunk * 40 + 40)
            .map(|i| ev_with(&format!("d{i}.example:443"), Some(&job_s), None, None))
            .collect();
        assert_eq!(post(&gw, &json!({"events": events})).await.status, 200);
    }
    let scope = format!("job:{job}");
    let in_scope: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT dest, reason, count FROM egress_event WHERE scope = $1 ORDER BY dest",
    )
    .bind(&scope)
    .fetch_all(&gw.pool)
    .await
    .unwrap();
    assert_eq!(in_scope.len(), 51, "50 distinct rows plus the fold row");
    let fold: Vec<_> = in_scope
        .iter()
        .filter(|(d, r, _)| d == "*" && r == "other")
        .collect();
    assert_eq!(fold.len(), 1);
    assert_eq!(fold[0].2, 70, "120 events - 50 kept");
    assert_eq!(
        total_count(&gw.pool, &scope).await,
        120,
        "nothing is lost, only folded"
    );
    // A destination already stored keeps counting under its own row beyond the cap.
    assert_eq!(
        post(
            &gw,
            &json!({"events": [ev_with("d0.example:443", Some(&job_s), None, None)]})
        )
        .await
        .status,
        200
    );
    let d0: i64 = sqlx::query_scalar(
        "SELECT count FROM egress_event WHERE scope = $1 AND dest = 'd0.example:443'",
    )
    .bind(&scope)
    .fetch_one(&gw.pool)
    .await
    .unwrap();
    assert_eq!(d0, 2);
    // Another job has its own budget.
    gw.clock.advance(Duration::from_secs(5));
    assert_eq!(post(&gw, &json!({"events": [ev_with("fresh.example:443", Some(&other_job.to_string()), None, None)]})).await.status, 200);
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM egress_event WHERE scope = $1")
        .bind(format!("job:{other_job}"))
        .fetch_one(&gw.pool)
        .await
        .unwrap();
    assert_eq!(n, 1);
    // Turn scope: the same rule for events that only name a turn.
    for chunk in 0..2 {
        gw.clock.advance(Duration::from_secs(5));
        let events: Vec<Value> = (chunk * 40..chunk * 40 + 40)
            .map(|i| ev_with(&format!("t{i}.example:443"), None, None, Some("turn-flood")))
            .collect();
        assert_eq!(post(&gw, &json!({"events": events})).await.status, 200);
    }
    let n: i64 =
        sqlx::query_scalar("SELECT count(*) FROM egress_event WHERE scope = 'turn:turn-flood'")
            .fetch_one(&gw.pool)
            .await
            .unwrap();
    assert_eq!(n, 51);
    assert_eq!(total_count(&gw.pool, "turn:turn-flood").await, 80);
}

#[tokio::test]
async fn unattributed_rows_cap_then_fold() {
    let gw = world().await;
    for chunk in 0..101 {
        gw.clock.advance(Duration::from_secs(1));
        let events: Vec<Value> = (chunk * 100..chunk * 100 + 100)
            .map(|i| ev(&format!("h{i}.example:443")))
            .collect();
        let got = post(&gw, &json!({"events": events})).await;
        assert_eq!(got.status, 200, "chunk {chunk}: {}", got.text);
        assert_eq!(got.json()["rate_limited"], 0, "chunk {chunk}");
    }
    let (rows_n, sum): (i64, i64) = sqlx::query_as(
        "SELECT count(*), SUM(count)::bigint FROM egress_event WHERE scope = 'unattributed'",
    )
    .fetch_one(&gw.pool)
    .await
    .unwrap();
    assert_eq!(rows_n, 10_001, "10000 distinct rows plus the fold row");
    assert_eq!(sum, 10_100, "every event is counted");
    let fold: i64 = sqlx::query_scalar("SELECT count FROM egress_event WHERE scope = 'unattributed' AND dest = '*' AND reason = 'other'").fetch_one(&gw.pool).await.unwrap();
    assert_eq!(fold, 100);
    // A workload event over the full budget folds into the unattributed fold row (no workload on it), and the fold row is never re-scoped.
    let user = insert_user(&gw.pool, "alice").await.0;
    let (job, js) = {
        let j = Uuid::new_v4();
        (j, j.to_string())
    };
    gw.clock.advance(Duration::from_secs(1));
    assert_eq!(
        post(
            &gw,
            &json!({"events": [ev_with("wl.example:443", Some(&js), None, None)]})
        )
        .await
        .status,
        200
    );
    let (fold_n, fold_wl): (i64, Option<String>) = sqlx::query_as(
        "SELECT count, workload FROM egress_event WHERE scope = 'unattributed' AND dest = '*'",
    )
    .fetch_one(&gw.pool)
    .await
    .unwrap();
    assert_eq!((fold_n, fold_wl), (101, None));
    assert_eq!(
        total_count(&gw.pool, "workload:%").await,
        0,
        "no row was added under the workload"
    );
    register_live_workload(&gw.pool, &workload(job, user))
        .await
        .unwrap();
    assert_eq!(
        post(
            &gw,
            &json!({"events": [ev_with("wl.example:443", Some(&js), None, None)]})
        )
        .await
        .status,
        200
    );
    let after: i64 = sqlx::query_scalar(
        "SELECT count FROM egress_event WHERE scope = 'unattributed' AND dest = '*'",
    )
    .fetch_one(&gw.pool)
    .await
    .unwrap();
    assert_eq!(after, 101, "the fold row stayed where it was");
    assert_eq!(total_count(&gw.pool, &format!("job:{job}")).await, 1);
}

#[tokio::test]
async fn per_principal_and_per_source_rate_limits_drop_and_count() {
    let gw = world().await;
    let (alice, bob) = (
        insert_user(&gw.pool, "alice").await.0,
        insert_user(&gw.pool, "bob").await.0,
    );
    let before = counter(r#"kubeclaw_egress_events_rate_limited_total{source="broker"}"#);
    let batch = |n: usize, p: Uuid, tag: &str| json!({"events": (0..n).map(|i| ev_with(&format!("{tag}{i}.example:443"), None, Some(p), None)).collect::<Vec<_>>()});
    let mut limited = 0u64;
    for _ in 0..6 {
        let got = post(&gw, &batch(100, alice, "a")).await;
        assert_eq!(
            got.status, 200,
            "a limited batch is still accepted: {}",
            got.text
        );
        limited += got.json()["rate_limited"].as_u64().unwrap();
    }
    assert_eq!(limited, 100, "burst 500 of 600");
    assert_eq!(
        total_count(&gw.pool, &format!("principal:{alice}")).await,
        500
    );
    // Another principal is not affected.
    assert_eq!(
        post(&gw, &batch(100, bob, "b")).await.json()["rate_limited"],
        0
    );
    // 100 per second come back.
    gw.clock.advance(Duration::from_secs(1));
    assert_eq!(
        post(&gw, &batch(100, alice, "c")).await.json()["rate_limited"],
        0
    );
    assert_eq!(
        post(&gw, &batch(1, alice, "d")).await.json()["rate_limited"],
        1
    );
    assert!(
        counter(r#"kubeclaw_egress_events_rate_limited_total{source="broker"}"#) - before >= 101,
        "counted in the metric (process-wide counter)"
    );
    // Events with no principal share the per-source bucket: burst 1000, then 200 per second.
    let anon = |tag: &str| json!({"events": (0..100).map(|i| ev(&format!("{tag}{i}.example:443"))).collect::<Vec<_>>()});
    let mut limited = 0u64;
    for i in 0..11 {
        limited += post(&gw, &anon(&format!("s{i}-"))).await.json()["rate_limited"]
            .as_u64()
            .unwrap();
    }
    assert_eq!(limited, 100);
    assert_eq!(total_count(&gw.pool, "unattributed").await, 1000);
    gw.clock.advance(Duration::from_secs(1));
    assert_eq!(post(&gw, &anon("u1-")).await.json()["rate_limited"], 0);
    assert_eq!(post(&gw, &anon("u2-")).await.json()["rate_limited"], 0);
    assert_eq!(post(&gw, &anon("u3-")).await.json()["rate_limited"], 100);
}

/// (scope, dest, count) of every row, ordered.
async fn scopes(pool: &PgPool) -> Vec<(String, String, i64)> {
    sqlx::query_as("SELECT scope, dest, count FROM egress_event ORDER BY scope, dest")
        .fetch_all(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn an_event_before_its_workload_row_is_backfilled_once() {
    let gw = world().await;
    let user = insert_user(&gw.pool, "alice").await.0;
    let job = Uuid::new_v4();
    let js = job.to_string();
    let upper = js.to_uppercase();
    // Before the row exists: stored under the workload (one with a turn of its own, one with an uppercase id).
    let got = post(
        &gw,
        &json!({"events": [
            ev_with("a.example:443", Some(&js), None, None),
            ev_with("b.example:443", Some(&upper), None, Some("turn-evt")),
            ev_with("a.example:443", Some(&js), None, None),
        ]}),
    )
    .await;
    assert_eq!(got.status, 200);
    let ws = format!("workload:{job}");
    assert_eq!(
        scopes(&gw.pool).await,
        vec![
            (ws.clone(), "a.example:443".into(), 2),
            (ws.clone(), "b.example:443".into(), 1)
        ]
    );
    // Registering only inserts the row (idempotent) and moves nothing.
    register_live_workload(&gw.pool, &workload(job, user))
        .await
        .unwrap();
    register_live_workload(&gw.pool, &workload(job, user))
        .await
        .unwrap();
    assert_eq!(scopes(&gw.pool).await.len(), 2);
    assert!(scopes(&gw.pool).await.iter().all(|r| r.0 == ws));
    let ids_before: Vec<i64> = sqlx::query_scalar("SELECT id FROM egress_event ORDER BY id")
        .fetch_all(&gw.pool)
        .await
        .unwrap();
    // The next event for the workload moves the rows under the job, merges counts, and the mapping wins over the event's own turn.
    assert_eq!(
        post(
            &gw,
            &json!({"events": [ev_with("a.example:443", Some(&js), None, None)]})
        )
        .await
        .status,
        200
    );
    let scope = format!("job:{job}");
    let ids_after: Vec<i64> = sqlx::query_scalar("SELECT id FROM egress_event ORDER BY id")
        .fetch_all(&gw.pool)
        .await
        .unwrap();
    assert_eq!(
        ids_after, ids_before,
        "a backfill re-scopes the rows in place: their ids do not change"
    );
    let attributed: Vec<Attributed> =
        sqlx::query_as("SELECT scope, dest, principal, job_id, turn_id, call_id, tool, count FROM egress_event ORDER BY dest").fetch_all(&gw.pool).await.unwrap();
    assert_eq!(
        attributed,
        vec![
            (
                scope.clone(),
                "a.example:443".into(),
                Some(user),
                Some(job),
                Some("turn-w".into()),
                Some("call-1".into()),
                Some("fetcher".into()),
                3
            ),
            (
                scope.clone(),
                "b.example:443".into(),
                Some(user),
                Some(job),
                Some("turn-w".into()),
                Some("call-1".into()),
                Some("fetcher".into()),
                1
            ),
        ]
    );
    // Once: later events only add to the same rows and nothing is left under the workload.
    assert_eq!(
        post(
            &gw,
            &json!({"events": [ev_with("a.example:443", Some(&js), None, Some("other-turn"))]})
        )
        .await
        .status,
        200
    );
    let after = scopes(&gw.pool).await;
    assert_eq!(
        after,
        vec![
            (scope.clone(), "a.example:443".into(), 4),
            (scope, "b.example:443".into(), 1)
        ]
    );
}

#[tokio::test]
async fn two_unregistered_workloads_of_one_turn_stay_separate_and_each_moves_on_its_own_registration(
) {
    let gw = world().await;
    let user = insert_user(&gw.pool, "alice").await.0;
    let (j1, j2) = (Uuid::new_v4(), Uuid::new_v4());
    let (s1, s2) = (j1.to_string(), j2.to_string());
    let got = post(
        &gw,
        &json!({"events": [ev_with("same.example:443", Some(&s1), None, Some("turn-x")), ev_with("same.example:443", Some(&s2), None, Some("turn-x"))]}),
    )
    .await;
    assert_eq!(got.status, 200);
    let rows = scopes(&gw.pool).await;
    assert_eq!(rows.len(), 2, "not merged under the turn: {rows:?}");
    assert!(rows
        .iter()
        .all(|r| r.0.starts_with("workload:") && r.2 == 1));
    register_live_workload(&gw.pool, &workload(j1, user))
        .await
        .unwrap();
    assert_eq!(
        post(
            &gw,
            &json!({"events": [ev_with("same.example:443", Some(&s1), None, None)]})
        )
        .await
        .status,
        200
    );
    let rows = scopes(&gw.pool).await;
    assert_eq!(rows.len(), 2);
    assert!(
        rows.contains(&(format!("job:{j1}"), "same.example:443".into(), 2)),
        "{rows:?}"
    );
    assert!(
        rows.contains(&(format!("workload:{j2}"), "same.example:443".into(), 1)),
        "the other workload did not move: {rows:?}"
    );
    register_live_workload(&gw.pool, &workload(j2, user))
        .await
        .unwrap();
    assert_eq!(
        post(
            &gw,
            &json!({"events": [ev_with("same.example:443", Some(&s2), None, None)]})
        )
        .await
        .status,
        200
    );
    let rows = scopes(&gw.pool).await;
    assert!(
        rows.contains(&(format!("job:{j2}"), "same.example:443".into(), 2)),
        "{rows:?}"
    );
    assert!(rows.iter().all(|r| r.0.starts_with("job:")));
}

#[tokio::test]
async fn a_backfill_respects_the_jobs_row_cap() {
    let gw = world().await;
    let user = insert_user(&gw.pool, "alice").await.0;
    let job = Uuid::new_v4();
    let js = job.to_string();
    for chunk in 0..2 {
        gw.clock.advance(Duration::from_secs(1));
        let events: Vec<Value> = (chunk * 40..chunk * 40 + 40)
            .map(|i| ev_with(&format!("d{i}.example:443"), Some(&js), None, None))
            .collect();
        assert_eq!(post(&gw, &json!({"events": events})).await.status, 200);
    }
    register_live_workload(&gw.pool, &workload(job, user))
        .await
        .unwrap();
    assert_eq!(
        post(
            &gw,
            &json!({"events": [ev_with("d0.example:443", Some(&js), None, None)]})
        )
        .await
        .status,
        200
    );
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM egress_event WHERE scope = $1")
        .bind(format!("job:{job}"))
        .fetch_one(&gw.pool)
        .await
        .unwrap();
    assert_eq!(n, 51, "the moved rows are folded past 50");
    assert_eq!(total_count(&gw.pool, &format!("job:{job}")).await, 81);
    assert_eq!(
        total_count(&gw.pool, "workload:%").await,
        0,
        "nothing is left under the workload"
    );
}

#[tokio::test]
async fn concurrent_ingest_of_the_same_key_makes_one_row_with_the_summed_count() {
    let gw = world().await;
    let at = chrono::Utc::now() - chrono::Duration::seconds(5);
    let mk = move || kubeclaw_store::egress::NewEvent {
        source: "broker",
        entry: "web-public".into(),
        dest: "race.example:443".into(),
        reason: "deny_list".into(),
        workload: None,
        principal: None,
        turn: Some("turn-race".into()),
        at,
        count: 1,
    };
    let run = move |pool: PgPool| async move {
        for _ in 0..15 {
            kubeclaw_store::egress::ingest(&pool, &[mk(), mk()])
                .await
                .unwrap();
        }
    };
    let (a, b) = tokio::join!(
        tokio::spawn(run(gw.pool.clone())),
        tokio::spawn(run(gw.pool.clone()))
    );
    a.unwrap();
    b.unwrap();
    assert_eq!(
        scopes(&gw.pool).await,
        vec![(
            "turn:turn-race".to_string(),
            "race.example:443".to_string(),
            60
        )]
    );
}

#[tokio::test]
async fn a_busy_write_lock_is_a_503_the_broker_retries() {
    let gw = world().await;
    let mut holder = gw.pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(kubeclaw_store::egress::WRITE_LOCK_KEY)
        .execute(&mut *holder)
        .await
        .unwrap();
    let started = std::time::Instant::now();
    let got = post(&gw, &json!({"events": [ev("a.example:443")]})).await;
    assert_eq!(got.status, 503, "{}", got.text);
    assert_eq!(got.headers.get("retry-after").unwrap(), "1");
    assert!(
        started.elapsed() >= Duration::from_millis(1500),
        "it waited for the lock timeout first"
    );
    holder.rollback().await.unwrap();
    assert!(rows(&gw.pool).await.is_empty());
    assert_eq!(
        post(&gw, &json!({"events": [ev("a.example:443")]}))
            .await
            .status,
        200,
        "free again"
    );
    assert_eq!(
        gw.state.pool_available(Pool::Egress),
        8,
        "the permit was released"
    );
}

#[tokio::test]
async fn egress_pool_429_with_retry_after() {
    let gw = world_with(&[
        ("KUBECLAW_GATEWAY_MAX_IN_FLIGHT_EGRESS", "1"),
        ("KUBECLAW_GATEWAY_MAX_IN_FLIGHT_PER_CALLER_EGRESS", "1"),
    ])
    .await;
    assert_eq!(gw.state.pool_available(Pool::Egress), 1);
    // The pool's only permit is held explicitly: no timing involved.
    let held = gw
        .state
        .hold_route_permit(Pool::Egress, "egress-report")
        .expect("the pool is free");
    assert_eq!(gw.state.pool_available(Pool::Egress), 0);
    let got = post(&gw, &json!({"events": [ev("a.example:443")]})).await;
    assert_eq!(
        (got.status, got.code().as_str()),
        (429, "concurrency_cap"),
        "{}",
        got.text
    );
    assert_eq!(got.headers.get("retry-after").unwrap(), "1");
    assert!(rows(&gw.pool).await.is_empty());
    drop(held);
    assert_eq!(gw.state.pool_available(Pool::Egress), 1);
    assert_eq!(
        post(&gw, &json!({"events": [ev("a.example:443")]}))
            .await
            .status,
        200,
        "the permit came back"
    );
}

#[tokio::test]
async fn text_is_cleaned_and_one_big_count_is_charged_at_most_one_burst() {
    let gw = world().await;
    let mut e = ev("MiXeD.Example.NET:443");
    e["entry"] = json!("web\u{200b}-public\u{202e}");
    e["turn"] = json!("t\u{feff}urn-z");
    e["count"] = json!(5000);
    assert_eq!(
        post(&gw, &json!({"events": [e.clone()]})).await.json()["rate_limited"],
        0,
        "one event over a burst still passes once"
    );
    let (entry, dest, turn, count): (String, String, Option<String>, i64) =
        sqlx::query_as("SELECT entry, dest, turn_id, count FROM egress_event")
            .fetch_one(&gw.pool)
            .await
            .unwrap();
    assert_eq!(
        (entry.as_str(), dest.as_str(), turn.as_deref(), count),
        ("web-public", "mixed.example.net:443", Some("turn-z"), 5000)
    );
    // `at` is clamped against the injected clock: a time just under the clock's now plus the skew is kept, further ahead is pulled back.
    gw.clock.advance(Duration::from_secs(3600));
    let future = (chrono::Utc::now() + chrono::Duration::seconds(3600 + 1000)).to_rfc3339();
    let mut f = ev("future.example:443");
    f["at"] = json!(future);
    assert_eq!(post(&gw, &json!({"events": [f]})).await.status, 200);
    let seen: chrono::DateTime<chrono::Utc> =
        sqlx::query_scalar("SELECT last_seen FROM egress_event WHERE dest = 'future.example:443'")
            .fetch_one(&gw.pool)
            .await
            .unwrap();
    let ahead = (seen - chrono::Utc::now()).num_seconds();
    assert!(
        (3600 + 200..=3600 + 310).contains(&ahead),
        "pulled back to the injected clock plus the 5 minute skew: {ahead}"
    );
}

#[tokio::test]
async fn the_route_is_post_only_and_defaults_the_egress_pool_to_eight() {
    let gw = world().await;
    assert_eq!(gw.state.pool_available(Pool::Egress), 8);
    let resp = reqwest::Client::new()
        .get(format!("http://{}/v1/egress-events", gw.addr))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 405);
    let text = kubeclaw_coordinator::metrics::render_all();
    assert!(
        text.contains(r#"kubeclaw_gateway_in_flight{pool="egress"} "#),
        "{text}"
    );
}

/// An event of an erased user is dropped, not stored: the answer counts it as `dropped` (not `accepted`) and the metric moves.
#[tokio::test]
async fn an_event_of_an_erased_user_is_dropped_and_counted() {
    let gw = world().await;
    let user = insert_user(&gw.pool, "erased-eve").await.0;
    sqlx::query(r#"UPDATE "user" SET erased_at = now(), status = 'disabled' WHERE id = $1"#)
        .bind(user)
        .execute(&gw.pool)
        .await
        .unwrap();
    let before = counter(r#"kubeclaw_egress_events_dropped_total{reason="erased"}"#);
    let got = post(
        &gw,
        &json!({"events": [ev_with("x.example:443", None, Some(user), None), ev("y.example:443")]}),
    )
    .await;
    assert_eq!(got.status, 200, "{}", got.text);
    let b = got.json();
    assert_eq!(
        (b["accepted"].as_u64(), b["dropped"].as_u64()),
        (Some(1), Some(1)),
        "{b}"
    );
    assert_eq!(
        rows(&gw.pool).await.len(),
        1,
        "only the event with no user is stored"
    );
    assert!(counter(r#"kubeclaw_egress_events_dropped_total{reason="erased"}"#) - before >= 1);
}

// ---- E3: the Hubble flow reader posts `source: cni` ----

const READER: &str = "kubeclaw-flow/reader";

/// A gateway whose reader identity is `READER`, with a TokenReview that believes the token's own subject (and counts its calls).
async fn world_cni() -> (Gw, Arc<FakeTokenReviewer>) {
    let reviewer = FakeTokenReviewer::trusting();
    let r = reviewer.clone();
    let gw = world_tweaked(&[], move |s| {
        s.with_token_reviewer(r).with_flow_reader(
            kubeclaw_coordinator::config::parse_flow_reader_service_account(Some(READER)).unwrap(),
        )
    })
    .await;
    (gw, reviewer)
}

fn sa_bearer(ns: &str, sa: &str) -> (&'static str, String) {
    (
        "authorization",
        format!("Bearer {}", sa_token(sa_claims(ns, sa, 600))),
    )
}

fn reader_bearer() -> (&'static str, String) {
    sa_bearer("kubeclaw-flow", "reader")
}

fn cni_ev(dest: &str, workload: Option<&str>) -> Value {
    let mut e = json!({"entry": "cni", "dest": dest, "reason": "network_policy", "at": "2026-12-08T10:13:20Z", "count": 3});
    if let Some(w) = workload {
        e["workload"] = json!(w);
    }
    e
}

fn cni_batch(events: Vec<Value>) -> Vec<u8> {
    serde_json::to_vec(&json!({"source": "cni", "events": events})).unwrap()
}

/// (source, scope, entry, dest, reason, count) of every row, ordered.
async fn rows_with_source(pool: &PgPool) -> Vec<(String, String, String, String, String, i64)> {
    sqlx::query_as("SELECT source, scope, entry, dest, reason, count FROM egress_event ORDER BY source, scope, entry, dest, reason").fetch_all(pool).await.unwrap()
}

#[tokio::test]
async fn a_flow_reader_token_posts_cni_events() {
    let (gw, reviewer) = world_cni().await;
    let user = insert_user(&gw.pool, "alice").await.0;
    let job = Uuid::new_v4();
    register_live_workload(&gw.pool, &workload(job, user))
        .await
        .unwrap();
    let body = cni_batch(vec![
        cni_ev("10.244.0.28:9003", Some(&job.to_string())),
        cni_ev("10.244.0.29:5432", Some("capability:echo")),
        cni_ev("[2001:db8::1]:443", None),
    ]);
    // One token for both posts: the review cache is keyed by the token's bytes, and a freshly minted one differs from the
    // last whenever the clock ticks over a second in between (its `exp` and `iat` are whole seconds).
    let bearer = reader_bearer();
    let got = send(&gw, std::slice::from_ref(&bearer), body.clone()).await;
    assert_eq!(got.status, 200, "{}", got.text);
    assert_eq!(got.json()["accepted"], 3);
    assert_eq!(got.json()["invalid"], 0);
    let rows = rows_with_source(&gw.pool).await;
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert!(
        rows.iter()
            .all(|r| r.0 == "cni" && r.2 == "cni" && r.4 == "network_policy"),
        "{rows:?}"
    );
    assert!(
        rows.iter()
            .any(|r| r.1 == format!("job:{job}") && r.3 == "10.244.0.28:9003" && r.5 == 3),
        "scoped to the job: {rows:?}"
    );
    assert!(
        rows.iter()
            .any(|r| r.1 == "unattributed" && r.3 == "[2001:db8::1]:443"),
        "{rows:?}"
    );
    // The admin filter finds them.
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM egress_event WHERE source = 'cni' AND job_id = $1"
        )
        .bind(job)
        .fetch_one(&gw.pool)
        .await
        .unwrap(),
        1
    );
    // A second post of the same token is served from the review cache: one TokenReview in all.
    assert_eq!(
        send(&gw, std::slice::from_ref(&bearer), body).await.status,
        200
    );
    assert_eq!(reviewer.calls(), 1, "the positive review is cached");
    assert_eq!(
        total_count(&gw.pool, "job:%").await,
        6,
        "folded into the same row"
    );
}

#[tokio::test]
async fn a_capability_service_account_cannot_post_cni() {
    let (gw, reviewer) = world_cni().await;
    let body = cni_batch(vec![cni_ev("10.244.0.28:9003", None)]);
    // A capability's SA, the reader's name in another namespace, and the reader's namespace with another SA.
    for (ns, sa) in [
        ("acme", "ext"),
        ("other", "reader"),
        ("kubeclaw-flow", "reader2"),
    ] {
        let got = send(&gw, &[sa_bearer(ns, sa)], body.clone()).await;
        assert_eq!(
            (got.status, got.code().as_str()),
            (403, "not_permitted"),
            "{ns}/{sa}: {}",
            got.text
        );
    }
    assert_eq!(
        reviewer.calls(),
        0,
        "a foreign identity never costs a TokenReview"
    );
    // The reader's claimed subject with a review that says otherwise (a forged token) is a 401.
    let forged = FakeTokenReviewer::new(|_| Ok(ReviewOutcome::default()));
    let gw2 = world_tweaked(&[], move |s| {
        s.with_token_reviewer(forged).with_flow_reader(
            kubeclaw_coordinator::config::parse_flow_reader_service_account(Some(READER)).unwrap(),
        )
    })
    .await;
    let got = send(&gw2, &[reader_bearer()], body.clone()).await;
    assert_eq!(
        (got.status, got.code().as_str()),
        (401, "invalid_token"),
        "{}",
        got.text
    );
    // A review that names another user than the token's subject is refused too.
    let other =
        FakeTokenReviewer::new(|_| Ok(ReviewOutcome::pod_bound("system:serviceaccount:acme:ext")));
    let gw3 = world_tweaked(&[], move |s| {
        s.with_token_reviewer(other).with_flow_reader(
            kubeclaw_coordinator::config::parse_flow_reader_service_account(Some(READER)).unwrap(),
        )
    })
    .await;
    assert_eq!(send(&gw3, &[reader_bearer()], body).await.status, 401);
    for gw in [&gw, &gw2, &gw3] {
        assert!(rows(&gw.pool).await.is_empty(), "nothing was stored");
    }
}

#[tokio::test]
async fn with_the_reader_configured_a_delegation_token_and_a_wrong_audience_token_are_401() {
    let (gw, reviewer) = world_cni().await;
    let body = cni_batch(vec![cni_ev("10.244.0.28:9003", None)]);
    let claims = DelegationClaims {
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
    };
    let delegation = gw
        .ring
        .mint_delegation(&claims, Duration::from_secs(120))
        .unwrap();
    let mut wrong_aud = sa_claims("kubeclaw-flow", "reader", 600);
    wrong_aud["aud"] = json!(["https://kubernetes.default.svc"]);
    for (what, token) in [
        ("delegation", delegation),
        ("wrong audience", sa_token(wrong_aud)),
    ] {
        let got = send(
            &gw,
            &[("authorization", format!("Bearer {token}"))],
            body.clone(),
        )
        .await;
        assert_eq!(
            (got.status, got.code().as_str()),
            (401, "invalid_token"),
            "{what}: {}",
            got.text
        );
    }
    assert_eq!(
        reviewer.calls(),
        0,
        "the pre-check rejects both before any TokenReview"
    );
    assert!(rows(&gw.pool).await.is_empty(), "nothing was stored");
}

#[tokio::test]
async fn an_egress_report_token_cannot_post_cni_and_the_reader_cannot_post_broker() {
    let (gw, _) = world_cni().await;
    let cni = cni_batch(vec![cni_ev("10.244.0.28:9003", None)]);
    let got = send(&gw, &[bearer(&gw)], cni.clone()).await;
    assert_eq!(
        (got.status, got.code().as_str()),
        (403, "not_permitted"),
        "{}",
        got.text
    );
    // The broker's own shapes are unchanged: no `source`, or an explicit `broker`.
    assert_eq!(
        post(&gw, &json!({"events": [ev("a.example:443")]}))
            .await
            .status,
        200
    );
    assert_eq!(
        post(
            &gw,
            &json!({"source": "broker", "events": [ev("b.example:443")]})
        )
        .await
        .status,
        200
    );
    // The reader: no source (= broker), an explicit broker, and a broker-shaped event under `cni` are all refused.
    let no_source = serde_json::to_vec(&json!({"events": [ev("c.example:443")]})).unwrap();
    let explicit =
        serde_json::to_vec(&json!({"source": "broker", "events": [ev("c.example:443")]})).unwrap();
    for body in [no_source, explicit] {
        let got = send(&gw, &[reader_bearer()], body).await;
        assert_eq!(
            (got.status, got.code().as_str()),
            (403, "not_permitted"),
            "{}",
            got.text
        );
    }
    // An unknown source is a malformed body, for either caller.
    let odd =
        serde_json::to_vec(&json!({"source": "other", "events": [ev("c.example:443")]})).unwrap();
    assert_eq!(send(&gw, &[reader_bearer()], odd.clone()).await.status, 400);
    assert_eq!(send(&gw, &[bearer(&gw)], odd).await.status, 400);
    let stored = rows_with_source(&gw.pool).await;
    assert_eq!(stored.len(), 2);
    assert!(stored.iter().all(|r| r.0 == "broker"), "{stored:?}");
}

#[tokio::test]
async fn unsupported_position_is_a_broker_reason_and_the_cni_source_refuses_it() {
    let (gw, _) = world_cni().await;
    let mut up = ev("a.example:443");
    up["reason"] = json!("unsupported_position");
    let got = post(&gw, &json!({"events": [up.clone()]})).await;
    assert_eq!(got.status, 200, "{}", got.text);
    assert_eq!(got.json()["accepted"], json!(1));
    let mut cni = cni_ev("10.244.0.1:80", None);
    cni["reason"] = json!("unsupported_position");
    assert_eq!(
        send(&gw, &[reader_bearer()], cni_batch(vec![cni]))
            .await
            .status,
        400
    );
    let stored = rows_with_source(&gw.pool).await;
    assert_eq!(stored.len(), 1, "{stored:?}");
    assert!(stored
        .iter()
        .all(|r| r.0 == "broker" && r.4 == "unsupported_position"));
}

#[tokio::test]
async fn cni_events_require_reason_network_policy_and_broker_events_refuse_it() {
    let (gw, _) = world_cni().await;
    // From the reader: a broker reason is skipped and counted, the valid one is stored.
    let mut wrong = cni_ev("10.244.0.1:80", None);
    wrong["reason"] = json!("not_admitted");
    let got = send(
        &gw,
        &[reader_bearer()],
        cni_batch(vec![wrong.clone(), cni_ev("10.244.0.2:80", None)]),
    )
    .await;
    assert_eq!(got.status, 200, "{}", got.text);
    assert_eq!(
        (
            got.json()["accepted"].clone(),
            got.json()["invalid"].clone()
        ),
        (json!(1), json!(1))
    );
    // A batch with only wrong-reason events has no valid event.
    assert_eq!(
        send(&gw, &[reader_bearer()], cni_batch(vec![wrong]))
            .await
            .status,
        400
    );
    // From the broker: `network_policy` is skipped and counted.
    let mut np = ev("a.example:443");
    np["reason"] = json!("network_policy");
    let got = post(&gw, &json!({"events": [np.clone(), ev("b.example:443")]})).await;
    assert_eq!(got.status, 200, "{}", got.text);
    assert_eq!(
        (
            got.json()["accepted"].clone(),
            got.json()["invalid"].clone()
        ),
        (json!(1), json!(1))
    );
    assert_eq!(post(&gw, &json!({"events": [np]})).await.status, 400);
    let stored = rows_with_source(&gw.pool).await;
    assert_eq!(stored.len(), 2, "{stored:?}");
    assert!(stored
        .iter()
        .any(|r| r.0 == "cni" && r.4 == "network_policy"));
    assert!(stored
        .iter()
        .any(|r| r.0 == "broker" && r.4 == "not_admitted"));
}

#[tokio::test]
async fn cni_posting_is_off_without_the_reader_identity() {
    let gw = world_tweaked(&[], |s| {
        s.with_token_reviewer(FakeTokenReviewer::trusting())
    })
    .await;
    let body = cni_batch(vec![cni_ev("10.244.0.28:9003", None)]);
    // A well-formed service account token is refused outright (and never reviewed); junk stays a 401.
    let got = send(&gw, &[reader_bearer()], body.clone()).await;
    assert_eq!(
        (got.status, got.code().as_str()),
        (403, "not_permitted"),
        "{}",
        got.text
    );
    assert_eq!(
        send(
            &gw,
            &[("authorization", "Bearer not.a.jwt".into())],
            body.clone()
        )
        .await
        .status,
        401
    );
    let got = send(&gw, &[bearer(&gw)], body).await;
    assert_eq!(
        got.status, 403,
        "the broker's token cannot post cni either: {}",
        got.text
    );
    assert!(rows(&gw.pool).await.is_empty());
}

#[tokio::test]
async fn cni_events_ignore_a_claimed_principal_and_use_their_own_source_bucket() {
    let (gw, _) = world_cni().await;
    let user = insert_user(&gw.pool, "alice").await.0;
    let mut e = cni_ev("10.244.0.5:80", None);
    e["principal"] = json!(user.to_string());
    e["turn"] = json!("turn-x");
    assert_eq!(
        send(&gw, &[reader_bearer()], cni_batch(vec![e]))
            .await
            .status,
        200
    );
    let scope: String = sqlx::query_scalar("SELECT scope FROM egress_event WHERE source = 'cni'")
        .fetch_one(&gw.pool)
        .await
        .unwrap();
    assert_eq!(
        scope, "unattributed",
        "only a registered Job attributes a CNI row"
    );
    // The broker's unattributed bucket is not the reader's: the reader spends its whole burst, the broker is unaffected.
    let mut big = cni_ev("10.244.0.6:80", None);
    big["count"] = json!(997); // the first event above took 3
    let got = send(&gw, &[reader_bearer()], cni_batch(vec![big])).await;
    assert_eq!(
        (got.status, got.json()["rate_limited"].clone()),
        (200, json!(0)),
        "{}",
        got.text
    );
    let got = send(
        &gw,
        &[reader_bearer()],
        cni_batch(vec![cni_ev("10.244.0.7:80", None)]),
    )
    .await;
    assert_eq!(
        got.json()["rate_limited"],
        3,
        "the reader's bucket is empty: {}",
        got.text
    );
    let mut big = ev("big.example:443");
    big["count"] = json!(1000);
    let got = post(&gw, &json!({"events": [big]})).await;
    assert_eq!(
        (got.status, got.json()["rate_limited"].clone()),
        (200, json!(0)),
        "{}",
        got.text
    );
}

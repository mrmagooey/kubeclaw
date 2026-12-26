//! G6a token exchange (docs/specs/2026-10-07-v2-workload-identity.md §7-§10, §14, §16): the real gateway router over a
//! real Postgres, driven over HTTP, with a `FakeTokenReviewer` standing in for the apiserver. The reviewer's call count
//! is what proves "the apiserver was / was not asked".
mod common;
use common::{gateway_code, grant_role, sa_claims, sa_token};

use kubeclaw_broker::{DelegationMode, KeyRing};
use kubeclaw_coordinator::gateway::exchange::ManualClock;
use kubeclaw_coordinator::gateway::token_review::{
    FakeTokenReviewer, ReviewOutcome, TokenReviewer,
};
use kubeclaw_coordinator::gateway::{router, GatewayConfig, GatewayState};
use kubeclaw_coordinator::turn::live::LiveTurns;
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_store::registry::{put_capability, CapabilityManifest, Uses, WorkloadDecl};
use serde_json::{json, Value};
use sqlx::PgPool;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;
use wiremock::{matchers, Mock, MockServer, ResponseTemplate};

const NS: &str = "acme-docs";
const SA: &str = "docs-index";
const HANG: Duration = Duration::from_secs(30);

struct W {
    addr: std::net::SocketAddr,
    pool: PgPool,
    ring: KeyRing,
    state: Arc<GatewayState>,
    clock: ManualClock,
    svc: Uuid,
    client: reqwest::Client,
    _upstream: MockServer,
    _g: kubeclaw_test_support::Guard,
}

fn manifest(name: &str, ns: &str, sa: &str) -> CapabilityManifest {
    CapabilityManifest {
        tool_timeouts: Default::default(),
        upstream: None,
        tools: None,
        approval_tools: Vec::new(),
        parallel_tools: Vec::new(),
        name: name.to_string(),
        image: format!("registry.example/{name}@sha256:{}", "0".repeat(64)),
        endpoint: format!("http://{name}.{ns}.svc.cluster.local:8080/mcp"),
        credentials: vec![],
        user_credentials: Vec::new(),
        hooks: vec![],
        hook_config: Default::default(),
        uses: Uses {
            llm: true,
            tasks: true,
            ..Default::default()
        },
        identity_claims: None,
        workload: Some(WorkloadDecl {
            namespace: ns.into(),
            service_account: sa.into(),
        }),
    }
}

async fn world_with(
    reviewer: Option<Arc<dyn TokenReviewer>>,
    tweak: impl FnOnce(GatewayState) -> GatewayState,
) -> W {
    let upstream = MockServer::start().await;
    Mock::given(matchers::method("POST"))
        .and(matchers::path("/anthropic/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"{"id":"msg_1","type":"message","usage":{"input_tokens":7,"output_tokens":3}}"#,
            "application/json",
        ))
        .mount(&upstream)
        .await;
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let ring = KeyRing::generate("k1");
    let clock = ManualClock::default();
    let config = GatewayConfig::from_lookup(|_| None)
        .unwrap()
        .with_default_model("m");
    let mut state = GatewayState::try_new(
        pool.clone(),
        Arc::new(SqlPolicyEngine::new(pool.clone())),
        Some(ring.clone()),
        Arc::new(LiveTurns::default()),
        config,
        &upstream.uri(),
    )
    .unwrap()
    .with_exchange_clock(clock.clock());
    if let Some(r) = reviewer {
        state = state.with_token_reviewer(r);
    }
    let state = Arc::new(tweak(state));
    state.set_output_rules(kubeclaw_coordinator::output_rules::OutputRules::empty());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(state.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    put_capability(&pool, &manifest("ext", NS, SA))
        .await
        .unwrap();
    let svc: Uuid = sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = 'svc:ext'"#)
        .fetch_one(&pool)
        .await
        .unwrap();
    grant_role(&pool, "user", &svc.to_string(), "invoke", "llm:messages").await;
    sqlx::query("INSERT INTO quota_bucket (principal, kind, tokens, capacity, refill_per_second) VALUES ($1, 'llm_call', 60, 60, 0)")
        .bind(svc)
        .execute(&pool)
        .await
        .unwrap();
    W {
        addr,
        pool,
        ring,
        state,
        clock,
        svc,
        client: reqwest::Client::new(),
        _upstream: upstream,
        _g: g,
    }
}

async fn world(reviewer: Arc<dyn TokenReviewer>) -> W {
    world_with(Some(reviewer), |s| s).await
}

fn valid_token() -> String {
    sa_token(sa_claims(NS, SA, 600))
}

/// A token for the registered pair that differs from every other (distinct `jti`): a forgery attempt or a re-mint.
fn token_n(n: usize) -> String {
    let mut c = sa_claims(NS, SA, 600);
    c["jti"] = json!(format!("n{n}"));
    sa_token(c)
}

impl W {
    async fn exchange_raw(&self, body: reqwest::Body) -> (u16, reqwest::header::HeaderMap, String) {
        let r = tokio::time::timeout(
            HANG,
            self.client
                .post(format!("http://{}/v1/service-token", self.addr))
                .body(body)
                .send(),
        )
        .await
        .expect("no hang")
        .unwrap();
        let (s, h) = (r.status().as_u16(), r.headers().clone());
        (s, h, r.text().await.unwrap_or_default())
    }
    async fn exchange(&self, token: &str) -> (u16, reqwest::header::HeaderMap, Value) {
        let (s, h, t) = self
            .exchange_raw(json!({"token": token}).to_string().into())
            .await;
        (s, h, serde_json::from_str(&t).unwrap_or(Value::Null))
    }
    async fn call_llm(&self, delegation: &str) -> (u16, String) {
        let r = self
            .client
            .post(format!("http://{}/v1/messages", self.addr))
            .header("x-kubeclaw-delegation", delegation)
            .json(&json!({"model": "m", "max_tokens": 10, "messages": []}))
            .send()
            .await
            .unwrap();
        (r.status().as_u16(), r.text().await.unwrap_or_default())
    }
    /// `(verdict, reason, via, principal)` of the exchange audit rows for `resource`, oldest first.
    async fn audit(&self, resource: &str) -> Vec<(String, String, Option<String>, Option<Uuid>)> {
        sqlx::query_as("SELECT verdict, reason, via, principal FROM authz_audit WHERE resource = $1 ORDER BY id")
            .bind(resource)
            .fetch_all(&self.pool)
            .await
            .unwrap()
    }
    async fn epoch(&self) -> i32 {
        sqlx::query_scalar(r#"SELECT token_epoch FROM "user" WHERE id = $1"#)
            .bind(self.svc)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
}

fn jwt_exp(token: &str) -> i64 {
    use base64::Engine as _;
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(token.split('.').nth(1).unwrap())
        .unwrap();
    serde_json::from_slice::<Value>(&payload).unwrap()["exp"]
        .as_i64()
        .unwrap()
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

#[tokio::test]
async fn a_valid_exchange_issues_a_service_delegation_with_the_documented_claims_and_ttl() {
    let r = FakeTokenReviewer::trusting();
    let w = world(r.clone()).await;
    let t0 = now_secs();
    let (s, headers, body) = w.exchange(&valid_token()).await;
    assert_eq!(s, 200, "{body}");
    assert_eq!(headers.get("cache-control").unwrap(), "no-store");
    assert!(headers
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("application/json"));
    let delegation = body["token"].as_str().unwrap();
    let claims = w.ring.verify_delegation(delegation).unwrap();
    assert_eq!(claims.sub, w.svc.to_string());
    assert_eq!(claims.via, "capability:ext");
    assert_eq!(claims.mode, DelegationMode::Service);
    assert_eq!((claims.depth, claims.epoch), (1, Some(0)));
    assert!(
        claims.turn_id.is_none()
            && claims.channel_instance.is_none()
            && claims.conversation_ref.is_none()
            && claims.task_id.is_none()
    );
    // SA token had 600 s left: exp = min(now + 600, now + 900) = the SA exp; expires_in states the whole seconds.
    assert_eq!(
        body["expires_at"].as_i64().unwrap(),
        jwt_exp(delegation),
        "the response states the instant the token encodes"
    );
    assert!(
        (599..=600).contains(&body["expires_in"].as_u64().unwrap()),
        "{body}"
    );
    assert!(jwt_exp(delegation) <= t0 + 601 && jwt_exp(delegation) >= t0 + 598);
    // A long-lived SA token is clamped to 15 minutes.
    let long = sa_token(sa_claims(NS, SA, 3600));
    let (_, _, body) = w.exchange(&long).await;
    assert!(
        (899..=900).contains(&body["expires_in"].as_u64().unwrap()),
        "{body}"
    );
    assert!(jwt_exp(body["token"].as_str().unwrap()) <= now_secs() + 901);
    // The exchanged token is an ordinary service token at the gateway: admitted, billed to svc:ext, audited
    // `via capability:ext`.
    let (s, text) = w.call_llm(delegation).await;
    assert_eq!(s, 200, "{text}");
    let tokens: f64 = sqlx::query_scalar(
        "SELECT tokens::float8 FROM quota_bucket WHERE principal = $1 AND kind = 'llm_call'",
    )
    .bind(w.svc)
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert!(tokens < 60.0, "billed to the service principal: {tokens}");
    let llm = w.audit("llm:messages").await;
    assert!(
        llm.iter().any(|(v, _, via, p)| v == "allow"
            && via.as_deref() == Some("capability:ext")
            && *p == Some(w.svc)),
        "{llm:?}"
    );
    // The exchange itself is audited: allow / exchanged / via workload:<ns>/<sa> / the service principal.
    let rows = w.audit("service-token:ext").await;
    assert_eq!(
        rows[0],
        (
            "allow".into(),
            "exchanged".into(),
            Some(format!("workload:{NS}/{SA}")),
            Some(w.svc)
        )
    );
    // A delegation token is not a SA token: presented to the exchange it is junk (invariant 8), never a second hop.
    let (s, _, _) = w.exchange(delegation).await;
    assert_eq!(s, 401);
    assert_eq!(
        r.calls(),
        2,
        "only the two real exchanges reached the reviewer"
    );
}

#[tokio::test]
async fn the_exchanged_token_drives_the_g5b_task_routes() {
    let w = world(FakeTokenReviewer::trusting()).await;
    let user = common::insert_user(&w.pool, "u").await;
    common::insert_channel(&w.pool, "chan").await;
    grant_role(
        &w.pool,
        "user",
        &user.0.to_string(),
        "invoke",
        "llm:messages",
    )
    .await;
    grant_role(
        &w.pool,
        "channel_instance",
        "chan",
        "invoke",
        "llm:messages",
    )
    .await;
    common::create_task_row(&w.pool, user, "chan", "conv", "ext", "scan-1", None).await;
    let (_, _, body) = w.exchange(&valid_token()).await;
    let t = body["token"].as_str().unwrap().to_string();
    let post = |path: &str, b: Value| {
        let (client, url, t) = (
            w.client.clone(),
            format!("http://{}{path}", w.addr),
            t.clone(),
        );
        async move {
            let r = client
                .post(url)
                .header("x-kubeclaw-delegation", t)
                .json(&b)
                .send()
                .await
                .unwrap();
            (r.status().as_u16(), r.text().await.unwrap())
        }
    };
    let (s, text) = post("/v1/tasks/scan-1/delegation", json!({})).await;
    assert_eq!(s, 200, "{text}");
    let task_token = serde_json::from_str::<Value>(&text).unwrap()["delegation"]
        .as_str()
        .unwrap()
        .to_string();
    let (s, text) = post(
        "/v1/tasks/scan-1/complete",
        json!({"content": [{"type": "text", "text": "done"}]}),
    )
    .await;
    assert_eq!(s, 202, "{text}");
    // The task delegation has its own ttl and keeps working after the exchanged token is gone (round-2 (e)): it is a
    // different token; verifying it needs no exchange.
    assert!(w.ring.verify_delegation(&task_token).is_ok());
}

#[tokio::test]
async fn the_exchanged_token_drives_a_capability_to_capability_mcp_call_until_the_principal_is_disabled(
) {
    use kubeclaw_coordinator::{CallResult, FakeCapability, McpTool};
    // N1 step 9: the callee's tool is resolved against its listing, so `x` must be listed.
    let fake = Arc::new(FakeCapability::new(
        vec![McpTool {
            name: "x".into(),
            description: "d".into(),
            input_schema: json!({"type": "object"}),
            title: None,
            output_schema: None,
            annotations: None,
        }],
        std::collections::HashMap::from([(
            "x".to_string(),
            CallResult {
                content: json!([{"type": "text", "text": "peer-ok"}]),
                is_error: false,
                structured_content: None,
            },
        )]),
    ));
    let f = fake.clone();
    let w = world_with(Some(FakeTokenReviewer::trusting()), move |s| {
        s.with_capabilities(f)
    })
    .await;
    // `ext` declares the callee in `uses.capabilities`; `peer` is a registered capability.
    sqlx::query("UPDATE capability_manifest SET uses = $1 WHERE name = 'ext'")
        .bind(json!({"llm": true, "capabilities": ["peer"]}))
        .execute(&w.pool)
        .await
        .unwrap();
    let mut peer = manifest("peer", "other-ns", "peer-sa");
    peer.workload = None;
    put_capability(&w.pool, &peer).await.unwrap();
    let (_, _, body) = w.exchange(&valid_token()).await;
    let token = body["token"].as_str().unwrap().to_string();
    let mcp = |tok: String| {
        let (client, url) = (w.client.clone(), format!("http://{}/mcp", w.addr));
        async move {
            let r = client
                .post(url)
                .header("x-kubeclaw-delegation", tok)
                .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                              "params": {"name": "peer__x", "arguments": {}}}))
                .send()
                .await
                .unwrap();
            (r.status().as_u16(), r.text().await.unwrap_or_default())
        }
    };
    // Declared but NOT granted: the policy engine refuses, the callee is never dialled.
    let (s, text) = mcp(token.clone()).await;
    assert_ne!(s, 200, "no grant, no call: {text}");
    assert!(fake.calls().is_empty(), "the callee was not dialled");
    // Granted: admitted, the callee is dialled once, with a child delegation at depth 2 for the same principal.
    grant_role(
        &w.pool,
        "user",
        &w.svc.to_string(),
        "invoke",
        "capability:peer",
    )
    .await;
    let (s, text) = mcp(token.clone()).await;
    assert_eq!(s, 200, "{text}");
    assert!(
        text.contains("peer-ok") && !text.contains("isError\":true"),
        "{text}"
    );
    // The fake also records the listing (tool name empty) that N1 step 9 takes before the call.
    let calls: Vec<_> = fake
        .calls_with_delegation()
        .into_iter()
        .filter(|(c, _)| !c.2.is_empty())
        .collect();
    assert_eq!(calls.len(), 1, "{calls:?}");
    let child = w
        .ring
        .verify_delegation(calls[0].1.as_deref().unwrap())
        .unwrap();
    assert_eq!(
        (child.sub, child.via.as_str(), child.depth),
        (w.svc.to_string(), "capability:peer", 2)
    );
    // Disabling the principal cuts the SAME token off at the very next /mcp request.
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(w.svc)
        .execute(&w.pool)
        .await
        .unwrap();
    let (s, text) = mcp(token).await;
    assert_eq!(
        (s, gateway_code(&text).as_str()),
        (403, "principal_disabled"),
        "{text}"
    );
    assert_eq!(
        fake.calls().iter().filter(|c| !c.2.is_empty()).count(),
        1,
        "and the callee is not dialled again"
    );
}

#[tokio::test]
async fn junk_wrong_audience_expired_and_unregistered_tokens_never_reach_the_reviewer() {
    let r = FakeTokenReviewer::trusting();
    let w = world(r.clone()).await;
    let mut other_aud = sa_claims(NS, SA, 600);
    other_aud["aud"] = json!(["other"]);
    let mut gateway_aud = sa_claims(NS, SA, 600);
    gateway_aud["aud"] = json!("kubeclaw-gateway");
    for (what, token, reason, resource) in [
        (
            "garbage",
            "not.a.jwt".to_string(),
            "precheck_malformed",
            "service-token:unknown",
        ),
        (
            "wrong audience",
            sa_token(other_aud),
            "precheck_audience",
            "service-token:unknown",
        ),
        (
            "the gateway's own audience",
            sa_token(gateway_aud),
            "precheck_audience",
            "service-token:unknown",
        ),
        (
            "expired",
            sa_token(sa_claims(NS, SA, -10)),
            "precheck_expired",
            "service-token:unknown",
        ),
        (
            "4 s left (SD10)",
            sa_token(sa_claims(NS, SA, 4)),
            "precheck_expired",
            "service-token:unknown",
        ),
        (
            "group form sub",
            sa_token({
                let mut c = sa_claims(NS, SA, 600);
                c["sub"] = json!("system:serviceaccounts:acme-docs");
                c
            }),
            "precheck_subject",
            "service-token:unknown",
        ),
        (
            "an unregistered SA",
            sa_token(sa_claims(NS, "someone-else", 600)),
            "precheck_unregistered_workload",
            "service-token:unknown",
        ),
        (
            "an unregistered namespace",
            sa_token(sa_claims("elsewhere", SA, 600)),
            "precheck_unregistered_workload",
            "service-token:unknown",
        ),
    ] {
        let (s, _, body) = w.exchange(&token).await;
        assert_eq!(s, 401, "{what}: {body}");
        assert_eq!(
            gateway_code(&body.to_string()),
            "invalid_workload_token",
            "{what}"
        );
        let rows = w.audit(resource).await;
        assert!(
            rows.iter()
                .any(|(v, r2, via, p)| v == "deny" && r2 == reason && via.is_none() && p.is_none()),
            "{what}: {rows:?}"
        );
        // Cases sharing a (resource, reason) slot (two precheck_audience, two precheck_expired, ...) would otherwise be
        // satisfied by the first row: the audit is deduplicated per slot per window and the clock is frozen.
        w.clock.advance(Duration::from_secs(61)); // fresh audit slot for every case (8 x 61 s stays under the 600 s tokens)
    }
    assert_eq!(r.calls(), 0, "none of them cost an apiserver call");
    assert!(
        w.state.exchange.failure.is_empty() && w.state.exchange.success.is_empty(),
        "and none created a limiter key"
    );
    // Positive control: the registered pair with a good token reaches the reviewer once and succeeds.
    assert_eq!(w.exchange(&valid_token()).await.0, 200);
    assert_eq!(r.calls(), 1);
}

#[tokio::test]
async fn review_refusals_are_one_uniform_401_with_the_cause_only_in_the_audit_row() {
    let mode = Arc::new(AtomicU8::new(0));
    let m = mode.clone();
    let user = |ns: &str, sa: &str| format!("system:serviceaccount:{ns}:{sa}");
    let (good_user, other_user) = (user(NS, SA), user(NS, "other"));
    let r = FakeTokenReviewer::new(move |_| {
        let mut o = ReviewOutcome::pod_bound(&good_user);
        match m.load(Ordering::SeqCst) {
            0 => {}
            1 => o.authenticated = false,
            2 => o.audiences.clear(),
            3 => o.username = Some(other_user.clone()),
            4 => o.extra.clear(),
            5 => o.error = Some("token has expired".into()),
            _ => unreachable!(),
        }
        Ok(o)
    });
    let w = world(r.clone()).await;
    // A SECOND registered capability owns the pair the reviewer claims to have authenticated (the confused deputy).
    put_capability(&w.pool, &manifest("other_cap", NS, "other"))
        .await
        .unwrap();
    let mut bodies = Vec::new();
    for (i, (code, reason)) in [
        (1u8, "review_unauthenticated"),
        (2, "review_audience"),
        (3, "review_subject_mismatch"),
        (4, "review_not_pod_bound"),
        (5, "review_unauthenticated"),
    ]
    .into_iter()
    .enumerate()
    {
        mode.store(code, Ordering::SeqCst);
        w.clock.advance(Duration::from_secs(61)); // fresh audit slot and refilled buckets for every case
        let (s, _, body) = w.exchange(&token_n(i)).await;
        assert_eq!(s, 401, "{reason}");
        bodies.push(body.to_string());
        let rows = w.audit("service-token:ext").await;
        let want = format!("{reason} (unverified claim)");
        assert!(
            rows.iter()
                .any(|(v, r2, via, p)| v == "deny" && *r2 == want && via.is_none() && p.is_none()),
            "{reason}: an unverified-claim row carries NO principal: {rows:?}"
        );
    }
    assert!(
        bodies.windows(2).all(|p| p[0] == p[1]),
        "SD2: every cause renders ONE identical body: {bodies:?}"
    );
    assert_eq!(r.calls(), 5);
    // The confused-deputy case issued NOTHING to either capability.
    assert!(w
        .audit("service-token:other_cap")
        .await
        .iter()
        .all(|(v, ..)| v != "allow"));
    // Positive control: the same token shape with a trusting answer succeeds.
    mode.store(0, Ordering::SeqCst);
    w.clock.advance(Duration::from_secs(61));
    assert_eq!(w.exchange(&token_n(99)).await.0, 200);
}

#[tokio::test]
async fn a_failed_review_is_never_cached_and_an_apiserver_error_is_a_503_that_charges_no_failure_bucket(
) {
    let mode = Arc::new(AtomicU8::new(1)); // 0 trust, 1 unauthenticated, 2 apiserver error
    let m = mode.clone();
    let user = format!("system:serviceaccount:{NS}:{SA}");
    let r = FakeTokenReviewer::new(move |_| match m.load(Ordering::SeqCst) {
        0 => Ok(ReviewOutcome::pod_bound(&user)),
        1 => Ok(ReviewOutcome::default()),
        _ => Err(anyhow::anyhow!("apiserver down")),
    });
    let w = world(r.clone()).await;
    let token = valid_token();
    assert_eq!(w.exchange(&token).await.0, 401);
    // The SAME token, now authentic: the reviewer must be asked again (a cached failure would pin it as bad).
    mode.store(0, Ordering::SeqCst);
    assert_eq!(w.exchange(&token).await.0, 200);
    assert_eq!(r.calls(), 2, "the failure was not cached");
    // 15 apiserver errors: each 503, none cached, none charged (the failure bucket holds 10).
    mode.store(2, Ordering::SeqCst);
    for i in 0..15 {
        let (s, _, body) = w.exchange(&token_n(i)).await;
        assert_eq!(
            (s, gateway_code(&body.to_string()).as_str()),
            (503, "token_review_unavailable")
        );
    }
    mode.store(0, Ordering::SeqCst);
    let (s, _, body) = w.exchange(&token_n(100)).await;
    assert_eq!(s, 200, "full buckets after 15 outages: {body}");
}

#[tokio::test]
async fn a_review_that_hangs_is_a_503_after_the_review_timeout() {
    struct Hang;
    #[async_trait::async_trait]
    impl TokenReviewer for Hang {
        async fn review(&self, _: &str) -> anyhow::Result<ReviewOutcome> {
            tokio::time::sleep(Duration::from_secs(3600)).await;
            unreachable!()
        }
    }
    let w = world_with(Some(Arc::new(Hang)), |s| {
        s.with_review_timeout(Duration::from_millis(100))
    })
    .await;
    let (s, _, body) = w.exchange(&valid_token()).await;
    assert_eq!(
        (s, gateway_code(&body.to_string()).as_str()),
        (503, "token_review_unavailable")
    );
}

#[tokio::test]
async fn a_pair_that_maps_to_two_capabilities_fails_closed() {
    let w = world(FakeTokenReviewer::trusting()).await;
    sqlx::query("DROP INDEX capability_manifest_workload_idx")
        .execute(&w.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, workload_namespace, workload_service_account) \
         VALUES ('dup', $1, 'http://dup.acme-docs.svc.cluster.local/mcp', '{}', '{}', $2, $3)",
    )
    .bind(format!("registry.example/dup@sha256:{}", "0".repeat(64)))
    .bind(NS)
    .bind(SA)
    .execute(&w.pool)
    .await
    .unwrap();
    let (s, _, body) = w.exchange(&valid_token()).await;
    assert_eq!(s, 500);
    assert_eq!(gateway_code(&body.to_string()), "internal_error");
    assert!(body.get("token").is_none() && !body.to_string().contains("expires_in"));
    let rows = w.audit("service-token:unknown").await;
    assert!(
        rows.iter().any(|(v, r, via, _)| v == "deny"
            && r == "mapping_ambiguous"
            && via.as_deref() == Some(&format!("workload:{NS}/{SA}")[..])),
        "{rows:?}"
    );
}

#[tokio::test]
async fn a_disabled_principal_is_403_and_enabling_it_restores_the_exchange() {
    let w = world(FakeTokenReviewer::trusting()).await;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(w.svc)
        .execute(&w.pool)
        .await
        .unwrap();
    let (s, _, body) = w.exchange(&valid_token()).await;
    assert_eq!(
        (s, gateway_code(&body.to_string()).as_str()),
        (403, "principal_disabled")
    );
    let rows = w.audit("service-token:ext").await;
    assert!(
        rows.iter().any(|(v, r, via, p)| v == "deny"
            && r == "principal_disabled"
            && via.as_deref() == Some(&format!("workload:{NS}/{SA}")[..])
            && *p == Some(w.svc)),
        "{rows:?}"
    );
    sqlx::query(r#"UPDATE "user" SET status = 'active' WHERE id = $1"#)
        .bind(w.svc)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(w.exchange(&token_n(1)).await.0, 200);
    // A missing principal row is the same refusal (positive control above: the capability itself is fine).
    sqlx::query(r#"DELETE FROM "user" WHERE id = $1"#)
        .bind(w.svc)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(w.exchange(&token_n(2)).await.0, 403);
}

#[tokio::test]
async fn rotating_the_epoch_revokes_issued_tokens_and_a_fresh_exchange_carries_the_new_epoch() {
    let w = world(FakeTokenReviewer::trusting()).await;
    let (_, _, b1) = w.exchange(&token_n(1)).await;
    let t1 = b1["token"].as_str().unwrap().to_string();
    assert_eq!(w.call_llm(&t1).await.0, 200);
    kubeclaw_store::identity::rotate_service_token_epoch(&w.pool, "ext")
        .await
        .unwrap();
    let (s, text) = w.call_llm(&t1).await;
    assert_eq!((s, gateway_code(&text).as_str()), (401, "token_revoked"));
    let (_, _, b2) = w.exchange(&token_n(2)).await;
    let t2 = b2["token"].as_str().unwrap();
    assert_eq!(w.ring.verify_delegation(t2).unwrap().epoch, Some(1));
    assert_eq!(w.call_llm(t2).await.0, 200);
}

#[tokio::test]
async fn adding_workload_to_a_capability_with_a_minted_token_revokes_that_token_at_the_gateway() {
    // The capability starts LEGACY with a hand-minted token (clarification (d)).
    let w = world(FakeTokenReviewer::trusting()).await;
    let mut legacy = manifest("ext", NS, SA);
    legacy.workload = None;
    put_capability(&w.pool, &legacy).await.unwrap(); // set -> absent: epoch 1
    let manual = w
        .ring
        .mint_delegation(
            &kubeclaw_broker::DelegationClaims {
                tree: None,
                cid: None,
                agent_run: None,
                guard_hops: None,
                sub: w.svc.to_string(),
                via: "capability:ext".into(),
                mode: DelegationMode::Service,
                turn_id: None,
                channel_instance: None,
                conversation_ref: None,
                depth: 1,
                epoch: Some(w.epoch().await),
                task_id: None,
                scope: kubeclaw_broker::ScopeClaim::Unscoped,
            },
            Duration::from_secs(3600),
        )
        .unwrap();
    assert_eq!(
        w.call_llm(&manual).await.0,
        200,
        "control: the manual token works while the capability is legacy"
    );
    put_capability(&w.pool, &manifest("ext", NS, SA))
        .await
        .unwrap(); // absent -> set: epoch bump
    let (s, text) = w.call_llm(&manual).await;
    assert_eq!((s, gateway_code(&text).as_str()), (401, "token_revoked"));
}

#[tokio::test]
async fn a_cached_review_skips_the_reviewer_but_not_the_principal_or_the_mapping() {
    let r = FakeTokenReviewer::trusting();
    let w = world(r.clone()).await;
    let token = valid_token();
    assert_eq!(w.exchange(&token).await.0, 200);
    assert_eq!(w.exchange(&token).await.0, 200);
    assert_eq!(r.calls(), 1, "the second exchange used the cache");
    // Disable AFTER the cached success: refused, still one reviewer call (round-2 (c)).
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(w.svc)
        .execute(&w.pool)
        .await
        .unwrap();
    let (s, _, body) = w.exchange(&token).await;
    assert_eq!(
        (s, gateway_code(&body.to_string()).as_str()),
        (403, "principal_disabled")
    );
    assert_eq!(r.calls(), 1);
    sqlx::query(r#"UPDATE "user" SET status = 'active' WHERE id = $1"#)
        .bind(w.svc)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        w.exchange(&token).await.0,
        200,
        "positive control: enabled again, still the cached review"
    );
    // Remove `workload` after a cached success: the next exchange is refused `mapping_missing`.
    let mut legacy = manifest("ext", NS, SA);
    legacy.workload = None;
    put_capability(&w.pool, &legacy).await.unwrap();
    let (s, _, body) = w.exchange(&token).await;
    assert_eq!(
        (s, gateway_code(&body.to_string()).as_str()),
        (401, "invalid_workload_token")
    );
    // (Removing `workload` makes the pair unregistered: the registered lookup refuses before the cache is consulted.)
    assert_eq!(r.calls(), 1, "and the reviewer was never asked again");
    let rows = w.audit("service-token:unknown").await;
    assert!(
        rows.iter()
            .any(|(_, r2, ..)| r2 == "precheck_unregistered_workload"),
        "{rows:?}"
    );
}

#[tokio::test]
async fn a_pair_deregistered_while_the_review_is_in_flight_is_refused_mapping_missing() {
    // The registered lookup (step 5) uses the UNVERIFIED claim; the mapping (step 10) uses the VERIFIED pair against the
    // live database. This reviewer removes `workload` while the review is "in flight" -- the only way to reach
    // `mapping_missing`.
    struct Deregistering(Arc<std::sync::OnceLock<PgPool>>);
    #[async_trait::async_trait]
    impl TokenReviewer for Deregistering {
        async fn review(&self, _: &str) -> anyhow::Result<ReviewOutcome> {
            let pool = self
                .0
                .get()
                .expect("the pool is set before the first exchange")
                .clone();
            let mut legacy = manifest("ext", NS, SA);
            legacy.workload = None;
            put_capability(&pool, &legacy).await?;
            Ok(ReviewOutcome::pod_bound(&format!(
                "system:serviceaccount:{NS}:{SA}"
            )))
        }
    }
    let slot = Arc::new(std::sync::OnceLock::new());
    let w = world(Arc::new(Deregistering(slot.clone()))).await;
    slot.set(w.pool.clone()).unwrap();
    let (s, _, body) = w.exchange(&valid_token()).await;
    assert_eq!(
        (s, gateway_code(&body.to_string()).as_str()),
        (401, "invalid_workload_token")
    );
    let rows = w.audit("service-token:unknown").await;
    assert!(
        rows.iter().any(|(v, r, via, p)| v == "deny"
            && r == "mapping_missing"
            && via.as_deref() == Some(&format!("workload:{NS}/{SA}")[..])
            && p.is_none()),
        "{rows:?}"
    );
    assert!(
        w.audit("service-token:ext")
            .await
            .iter()
            .all(|(v, ..)| v != "allow"),
        "nothing was issued"
    );
}

#[tokio::test]
async fn a_forged_flood_drains_only_the_failure_bucket_and_a_cached_token_is_exempt() {
    let mode = Arc::new(AtomicU8::new(1)); // 1 = reject every review, 0 = trust
    let m = mode.clone();
    let user = format!("system:serviceaccount:{NS}:{SA}");
    let r = FakeTokenReviewer::new(move |_| {
        Ok(if m.load(Ordering::SeqCst) == 0 {
            ReviewOutcome::pod_bound(&user)
        } else {
            ReviewOutcome::default()
        })
    });
    let w = world(r.clone()).await;
    // Prime the cache with one real success (trust), then flood with forgeries.
    mode.store(0, Ordering::SeqCst);
    let primed = valid_token();
    assert_eq!(w.exchange(&primed).await.0, 200);
    mode.store(1, Ordering::SeqCst);
    let mut statuses = Vec::new();
    let mut retry_after = None;
    for i in 0..200 {
        let (s, h, _) = w.exchange(&token_n(i)).await;
        if s == 429 {
            retry_after = retry_after.or(h
                .get("retry-after")
                .map(|v| v.to_str().unwrap().to_string()));
        }
        statuses.push(s);
    }
    assert_eq!(
        statuses.iter().filter(|s| **s == 401).count(),
        10,
        "failure capacity 10 (the clock is frozen)"
    );
    assert_eq!(statuses.iter().filter(|s| **s == 429).count(), 190);
    assert_eq!(
        r.calls(),
        1 + 10,
        "the apiserver was asked 10 times for the flood"
    );
    assert_eq!(
        retry_after.as_deref(),
        Some("6"),
        "10 per minute refills one token in six seconds"
    );
    // The success allowance is untouched: the cached token still exchanges while the failure bucket is empty.
    assert_eq!(w.exchange(&primed).await.0, 200);
    assert_eq!(r.calls(), 11);
    // A NEW token for the same pair (a cache miss) is delayed by the flood (R214) ...
    mode.store(0, Ordering::SeqCst);
    let fresh = token_n(1000);
    assert_eq!(w.exchange(&fresh).await.0, 429);
    // ... until the bucket refills.
    w.clock.advance(Duration::from_secs(7));
    assert_eq!(w.exchange(&fresh).await.0, 200);
    let rows = w.audit("service-token:ext").await;
    assert_eq!(
        rows.iter()
            .filter(|(_, r2, ..)| r2 == "rate_limited_failure")
            .count(),
        1,
        "unverified rows: once a minute per (resource, reason)"
    );
}

#[tokio::test]
async fn the_success_allowance_limits_a_cached_token_to_twenty_a_minute() {
    let r = FakeTokenReviewer::trusting();
    let w = world(r.clone()).await;
    let token = valid_token();
    let mut ok = 0;
    let mut limited = None;
    for _ in 0..25 {
        let (s, h, _) = w.exchange(&token).await;
        match s {
            200 => ok += 1,
            429 => limited = Some(h.get("retry-after").unwrap().to_str().unwrap().to_string()),
            other => panic!("{other}"),
        }
    }
    assert_eq!(ok, 20);
    assert_eq!(limited.as_deref(), Some("3"));
    assert_eq!(r.calls(), 1);
    w.clock.advance(Duration::from_secs(3));
    assert_eq!(
        w.exchange(&token).await.0,
        200,
        "positive control: three seconds refill one"
    );
}

#[tokio::test]
async fn the_global_review_bucket_bounds_apiserver_calls_across_pairs() {
    let r = FakeTokenReviewer::trusting();
    let w = world(r.clone()).await;
    for i in 0..100 {
        put_capability(
            &w.pool,
            &manifest(&format!("g{i}"), "grid", &format!("sa{i}")),
        )
        .await
        .unwrap();
    }
    let mut codes = Vec::new();
    for i in 0..100 {
        codes.push(
            w.exchange(&sa_token(sa_claims("grid", &format!("sa{i}"), 600)))
                .await
                .0,
        );
    }
    assert_eq!(codes.iter().filter(|c| **c == 200).count(), 50);
    assert_eq!(codes.iter().filter(|c| **c == 429).count(), 50);
    assert_eq!(r.calls(), 50, "capacity 50, frozen clock");
    w.clock.advance(Duration::from_secs(1)); // 10 per second
    assert_eq!(
        w.exchange(&sa_token(sa_claims("grid", "sa99", 600)))
            .await
            .0,
        200
    );
    assert_eq!(r.calls(), 51);
}

#[tokio::test]
async fn junk_floods_are_free_and_unverified_audit_rows_are_limited_but_verified_rows_are_not() {
    let r = FakeTokenReviewer::trusting();
    let w = world(r.clone()).await;
    for i in 0..200 {
        let (s, ..) = w.exchange(&format!("junk{i}")).await;
        assert_eq!(s, 401);
    }
    assert_eq!(r.calls(), 0);
    assert!(w.state.exchange.failure.is_empty());
    assert_eq!(
        w.audit("service-token:unknown").await.len(),
        1,
        "200 identical refusals, ONE row this minute"
    );
    w.clock.advance(Duration::from_secs(61));
    w.exchange("junk-again").await;
    assert_eq!(
        w.audit("service-token:unknown").await.len(),
        2,
        "a minute later the slot reopens"
    );
    // Verified refusals are never rate-limited: three disabled-principal refusals leave three rows.
    let token = valid_token();
    assert_eq!(w.exchange(&token).await.0, 200);
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(w.svc)
        .execute(&w.pool)
        .await
        .unwrap();
    for _ in 0..3 {
        assert_eq!(w.exchange(&token).await.0, 403);
    }
    let denied = w
        .audit("service-token:ext")
        .await
        .into_iter()
        .filter(|(v, r2, ..)| v == "deny" && r2 == "principal_disabled")
        .count();
    assert_eq!(denied, 3);
}

#[tokio::test]
async fn an_audit_write_failure_on_a_success_returns_no_token() {
    let w = world(FakeTokenReviewer::trusting()).await;
    sqlx::query("ALTER TABLE authz_audit ADD CONSTRAINT no_exchange CHECK (reason <> 'exchanged') NOT VALID")
        .execute(&w.pool)
        .await
        .unwrap();
    let (s, _, body) = w.exchange(&valid_token()).await;
    assert_eq!(
        (s, gateway_code(&body.to_string()).as_str()),
        (500, "internal_error")
    );
    assert!(body.get("token").is_none());
    assert!(
        w.state.exchange.success.is_empty(),
        "and the success allowance was not spent"
    );
    sqlx::query("ALTER TABLE authz_audit DROP CONSTRAINT no_exchange")
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(w.exchange(&token_n(5)).await.0, 200, "positive control");
}

#[tokio::test]
async fn body_handling_table() {
    let w = world(FakeTokenReviewer::trusting()).await;
    let msg = "invalid_request_error: the body must be {\"token\": \"<service account token>\"}";
    let t = valid_token();
    for (what, body) in [
        ("empty", String::new()),
        ("not json", "nope".to_string()),
        ("an array", "[]".to_string()),
        ("no token", "{}".to_string()),
        ("token a number", r#"{"token":1}"#.to_string()),
        ("token null", r#"{"token":null}"#.to_string()),
        ("token empty", r#"{"token":""}"#.to_string()),
        ("an extra key", format!(r#"{{"token":"{t}","x":1}}"#)),
        ("a differently named key", format!(r#"{{"tokens":"{t}"}}"#)),
        (
            "a duplicate token key",
            format!(r#"{{"token":"{t}","token":"{t}"}}"#),
        ),
        (
            "a case-folded duplicate",
            format!(r#"{{"token":"{t}","Token":"x"}}"#),
        ),
        (
            "8193-byte token",
            format!(r#"{{"token":"{}"}}"#, "a".repeat(8193)),
        ),
    ] {
        let (s, _, text) = w.exchange_raw(body.into()).await;
        assert_eq!(s, 400, "{what}: {text}");
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["error"]["message"], msg, "{what}: {text}");
    }
    // Boundary + positive control: an 8192-byte token and a plain one are WELL-FORMED bodies (401/200, not 400).
    assert_eq!(
        w.exchange_raw(format!(r#"{{"token":"{}"}}"#, "a".repeat(8192)).into())
            .await
            .0,
        401
    );
    assert_eq!(
        w.exchange_raw(format!(r#"{{"token":"{t}"}}"#).into())
            .await
            .0,
        200
    );
    // 413 over the 16 KiB cap (declared length and streamed).
    let (s, _, text) = w
        .exchange_raw(format!(r#"{{"token":"{}"}}"#, "a".repeat(17 * 1024)).into())
        .await;
    assert_eq!(
        (s, gateway_code(&text).as_str()),
        (413, "request_too_large")
    );
    // Routing: GET is the existing 405 shape, a sibling path 404.
    let get = w
        .client
        .get(format!("http://{}/v1/service-token", w.addr))
        .send()
        .await
        .unwrap();
    assert_eq!(get.status().as_u16(), 405);
    let other = w
        .client
        .post(format!("http://{}/v1/service-tokens", w.addr))
        .send()
        .await
        .unwrap();
    assert_eq!(other.status().as_u16(), 404);
}

#[tokio::test]
async fn without_a_reviewer_the_route_is_a_404_operation_not_configured() {
    let w = world_with(None, |s| s).await;
    let (s, _, body) = w.exchange(&valid_token()).await;
    assert_eq!(
        (s, gateway_code(&body.to_string()).as_str()),
        (404, "operation_not_configured")
    );
}

#[tokio::test]
async fn a_stalled_body_is_a_408_and_a_full_house_is_a_429_concurrency_cap() {
    let w = world_with(Some(FakeTokenReviewer::trusting()), |s| {
        s.with_body_read_timeout(Duration::from_millis(1500))
            .with_max_pre_auth(1)
            .with_pools(kubeclaw_coordinator::gateway::permits::PoolConfig::uniform(
                1,
            ))
    })
    .await;
    let stalled = || {
        reqwest::Body::wrap_stream(futures::stream::pending::<
            Result<bytes::Bytes, std::io::Error>,
        >())
    };
    // The first request holds the only permit while its body never arrives ...
    let first = tokio::spawn({
        let (client, url) = (
            w.client.clone(),
            format!("http://{}/v1/service-token", w.addr),
        );
        async move {
            client
                .post(url)
                .body(stalled())
                .send()
                .await
                .unwrap()
                .status()
                .as_u16()
        }
    });
    let start = std::time::Instant::now();
    while w.state.pre_auth_available() != 0 {
        assert!(
            start.elapsed() < HANG,
            "the first request never took its permit"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // ... so a second request is refused immediately.
    let (s, _, body) = w.exchange(&valid_token()).await;
    assert_eq!(
        (s, gateway_code(&body.to_string()).as_str()),
        (429, "concurrency_cap")
    );
    // The stalled one ends 408 once the (shortened) body deadline passes, freeing the permit.
    assert_eq!(first.await.unwrap(), 408);
    assert_eq!(
        w.exchange(&token_n(1)).await.0,
        200,
        "positive control: the permit came back"
    );
}

#[tokio::test]
async fn a_review_claiming_another_registered_identity_is_refused_not_mapped_through_the_claim() {
    // Route-level proof of the confused-deputy guard (mutation target): the token CLAIMS ext's pair, the reviewer says
    // the caller is `other`'s ServiceAccount. Without the subject check the claim would be mapped and ext's token
    // issued to other's pod.
    let user = format!("system:serviceaccount:{NS}:other");
    let r = FakeTokenReviewer::new(move |_| Ok(ReviewOutcome::pod_bound(&user)));
    let w = world(r).await;
    put_capability(&w.pool, &manifest("other_cap", NS, "other"))
        .await
        .unwrap();
    let (s, _, body) = w.exchange(&valid_token()).await;
    assert_eq!(
        (s, gateway_code(&body.to_string()).as_str()),
        (401, "invalid_workload_token")
    );
    assert!(body.get("token").is_none());
}

// ---------- Task 5 review rulings: cache lifetime cap, limiter wiring, review timeout, cache-hit rechecks, log hygiene ----------

#[tokio::test]
async fn a_cached_review_never_outlives_fifteen_minutes_even_for_an_extended_expiry_sa_token() {
    use kubeclaw_coordinator::gateway::exchange::token_key;
    let w = world(FakeTokenReviewer::trusting()).await;
    let long = sa_token(sa_claims(NS, SA, 6 * 3600));
    let t0 = now_secs();
    assert_eq!(w.exchange(&long).await.0, 200);
    let exp = w
        .state
        .exchange
        .cache
        .expiry_of(&token_key(&long))
        .expect("a verified review is cached");
    assert!(
        (t0 + 898..=now_secs() + 900).contains(&exp),
        "cache entry expires at min(SA exp, now + 15 min): {exp} vs {t0}"
    );
    // A short-lived token keeps its own (earlier) exp.
    let short = sa_token(sa_claims(NS, SA, 120));
    assert_eq!(w.exchange(&short).await.0, 200);
    let exp = w
        .state
        .exchange
        .cache
        .expiry_of(&token_key(&short))
        .unwrap();
    assert!(exp <= now_secs() + 120 && exp >= t0 + 118, "{exp}");
}

#[tokio::test]
async fn each_rate_limit_is_a_429_with_its_own_audit_reason_at_its_own_capacity() {
    // SD3 wiring: success allowance 20, global review bucket 50 (the failure bucket's 10 is pinned by the flood test).
    let w = world(FakeTokenReviewer::trusting()).await;
    let token = valid_token();
    for _ in 0..20 {
        assert_eq!(w.exchange(&token).await.0, 200);
    }
    let (s, h, body) = w.exchange(&token).await;
    assert_eq!(
        (s, gateway_code(&body.to_string()).as_str()),
        (429, "exchange_rate_limited"),
        "{body}"
    );
    assert!(h.get("retry-after").is_some());
    let rows = w.audit("service-token:ext").await;
    assert_eq!(
        rows.iter()
            .filter(|(_, r, ..)| r == "rate_limited_success")
            .count(),
        1
    );

    let w = world(FakeTokenReviewer::trusting()).await;
    for i in 0..50 {
        put_capability(
            &w.pool,
            &manifest(&format!("g{i}"), "grid", &format!("sa{i}")),
        )
        .await
        .unwrap();
    }
    put_capability(&w.pool, &manifest("g50", "grid", "sa50"))
        .await
        .unwrap();
    for i in 0..50 {
        assert_eq!(
            w.exchange(&sa_token(sa_claims("grid", &format!("sa{i}"), 600)))
                .await
                .0,
            200
        );
    }
    let (s, _, body) = w.exchange(&sa_token(sa_claims("grid", "sa50", 600))).await;
    assert_eq!(s, 429, "{body}");
    let rows = w.audit("service-token:g50").await;
    assert!(
        rows.iter()
            .any(|(v, r, ..)| v == "deny" && r == "rate_limited_global"),
        "{rows:?}"
    );
}

#[tokio::test]
async fn apiserver_errors_and_timeouts_spend_the_global_bucket_but_never_the_pairs_failure_bucket_or_the_cache(
) {
    // P1: the global bucket bounds apiserver CALLS, so a call that errored still spent it.
    let r = FakeTokenReviewer::new(|_| Err(anyhow::anyhow!("apiserver down")));
    let w = world(r.clone()).await;
    for i in 0..50 {
        let (s, _, body) = w.exchange(&token_n(i)).await;
        assert_eq!(
            (s, gateway_code(&body.to_string()).as_str()),
            (503, "token_review_unavailable")
        );
    }
    let (s, ..) = w.exchange(&token_n(50)).await;
    assert_eq!(
        s, 429,
        "the 51st call within the second finds the global bucket empty"
    );
    assert_eq!(r.calls(), 50);
    assert!(
        w.state.exchange.failure.is_empty(),
        "no failure bucket was charged"
    );
    assert!(w.state.exchange.cache.is_empty(), "nothing was cached");

    struct Hang;
    #[async_trait::async_trait]
    impl TokenReviewer for Hang {
        async fn review(&self, _: &str) -> anyhow::Result<ReviewOutcome> {
            std::future::pending().await
        }
    }
    let w = world_with(Some(Arc::new(Hang)), |s| {
        s.with_review_timeout(Duration::from_millis(50))
    })
    .await;
    for i in 0..12 {
        let (s, ..) = w.exchange(&token_n(i)).await;
        assert_eq!(s, 503);
    }
    assert!(w.state.exchange.failure.is_empty() && w.state.exchange.cache.is_empty());
    assert!(w.state.exchange.success.is_empty());
}

#[tokio::test]
async fn a_cache_hit_still_picks_up_a_rotated_epoch() {
    let r = FakeTokenReviewer::trusting();
    let w = world(r.clone()).await;
    let token = valid_token();
    let (_, _, b1) = w.exchange(&token).await;
    assert_eq!(
        w.ring
            .verify_delegation(b1["token"].as_str().unwrap())
            .unwrap()
            .epoch,
        Some(0)
    );
    kubeclaw_store::identity::rotate_service_token_epoch(&w.pool, "ext")
        .await
        .unwrap();
    let (s, _, b2) = w.exchange(&token).await;
    assert_eq!(s, 200);
    assert_eq!(
        w.ring
            .verify_delegation(b2["token"].as_str().unwrap())
            .unwrap()
            .epoch,
        Some(1),
        "epoch read live, not cached"
    );
    assert_eq!(r.calls(), 1, "and it was served from the review cache");
}

#[tokio::test]
async fn a_reviewer_error_that_echoes_the_token_is_logged_without_it() {
    let buf = common::shared_log_buf();
    let token = token_n(777);
    let payload = token.split('.').nth(1).unwrap().to_string();
    let t = token.clone();
    let r = FakeTokenReviewer::new(move |_| Err(anyhow::anyhow!("request failed for token {t}")));
    let w = world(r).await;
    assert_eq!(w.exchange(&token).await.0, 503);
    let logs = String::from_utf8_lossy(&buf.lock().unwrap()).to_string();
    assert!(logs.contains("TokenReview failed"), "the failure is logged");
    assert!(
        !logs.contains(&token) && !logs.contains(&payload),
        "no token material in the logs"
    );
}

#[tokio::test]
async fn review_unavailable_503s_write_one_deduped_unverified_audit_row_error_and_timeout_alike() {
    // Error path.
    let r = FakeTokenReviewer::new(|_| Err(anyhow::anyhow!("apiserver down")));
    let w = world(r.clone()).await;
    assert!(w.audit("service-token:ext").await.is_empty());
    for i in 0..3 {
        assert_eq!(w.exchange(&token_n(i)).await.0, 503);
    }
    let rows = w.audit("service-token:ext").await;
    assert_eq!(
        rows,
        vec![(
            "deny".to_string(),
            "review_unavailable".to_string(),
            None,
            None
        )],
        "three 503s inside one minute leave ONE unverified row (no via, no principal)"
    );
    w.clock.advance(Duration::from_secs(61));
    assert_eq!(w.exchange(&token_n(9)).await.0, 503);
    assert_eq!(
        w.audit("service-token:ext").await.len(),
        2,
        "a new minute writes a new row"
    );

    // Timeout path.
    struct Hang;
    #[async_trait::async_trait]
    impl TokenReviewer for Hang {
        async fn review(&self, _: &str) -> anyhow::Result<ReviewOutcome> {
            std::future::pending().await
        }
    }
    let w = world_with(Some(Arc::new(Hang)), |s| {
        s.with_review_timeout(Duration::from_millis(50))
    })
    .await;
    for i in 0..2 {
        assert_eq!(w.exchange(&token_n(i)).await.0, 503);
    }
    assert_eq!(
        w.audit("service-token:ext").await,
        vec![(
            "deny".to_string(),
            "review_unavailable".to_string(),
            None,
            None
        )]
    );
}

/// A reviewer whose TokenReview never answers.
struct HangingReviewer;

#[async_trait::async_trait]
impl TokenReviewer for HangingReviewer {
    async fn review(
        &self,
        _token: &str,
    ) -> anyhow::Result<kubeclaw_coordinator::gateway::token_review::ReviewOutcome> {
        std::future::pending().await
    }
}

/// C4: the credential is not verified until the review answers, so a pending review holds a pre-auth permit and NO `other` permit.
#[tokio::test]
async fn a_pending_token_review_holds_a_pre_auth_permit_and_no_other_permit() {
    use kubeclaw_coordinator::gateway::permits::Pool;
    let w = Arc::new(world_with(Some(Arc::new(HangingReviewer)), |s| s).await);
    let (pre, other) = (
        w.state.pre_auth_available(),
        w.state.pool_available(Pool::Other),
    );
    let held = tokio::spawn({
        let w = w.clone();
        async move { w.exchange(&valid_token()).await.0 }
    });
    let start = std::time::Instant::now();
    while w.state.pre_auth_available() != pre - 1 {
        assert!(
            start.elapsed() < HANG,
            "the request never took its pre-auth permit"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        w.state.pool_available(Pool::Other),
        other,
        "an unverified exchange holds no `other` permit"
    );
    assert_eq!(
        w.state.pre_auth_available(),
        pre - 1,
        "it still holds its pre-auth permit"
    );
    held.abort();
    let _ = held.await;
    let start = std::time::Instant::now();
    while w.state.pre_auth_available() != pre {
        assert!(
            start.elapsed() < HANG,
            "the pre-auth permit was not released"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

//! G6b (docs/specs/2026-10-08-v2-capability-credentials.md §15.2): third-party credentials through the
//! workload-identity exchange. The real gateway router over a real Postgres, driven over HTTP, with a
//! `FakeTokenReviewer` standing in for the apiserver (needs the coordinator `test-fakes` feature: the self
//! dev-dependency enables it).
mod common;
use common::{gateway_code, grant_role, sa_claims, sa_token};

use kubeclaw_broker::{Catalog, CatalogEntry, CredentialPosition, Destination, KeyRing, SecretRef};
use kubeclaw_coordinator::gateway::exchange::ManualClock;
use kubeclaw_coordinator::gateway::token_review::FakeTokenReviewer;
use kubeclaw_coordinator::gateway::{router, GatewayConfig, GatewayState};
use kubeclaw_coordinator::turn::live::LiveTurns;
use kubeclaw_policy::{AuthzRequest, Decision, PermissionSet, PolicyEngine, SqlPolicyEngine};
use kubeclaw_store::registry::{put_capability, CapabilityManifest, Uses, WorkloadDecl};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

const NS: &str = "acme-docs";
const SA: &str = "docs-index";
const HANG: Duration = Duration::from_secs(30);

fn entry(id: &str, destination: Destination) -> CatalogEntry {
    CatalogEntry {
        websocket: false,
        id: id.to_string(),
        destination,
        scheme: Default::default(),
        position: CredentialPosition::Header,
        base_url_envs: Default::default(),
        credential_ref: Some(SecretRef {
            kind: "Secret".into(),
            name: "broker-credentials".into(),
            key: "k".into(),
        }),
    }
}

fn host(id: &str) -> CatalogEntry {
    entry(
        id,
        Destination::Host {
            host: "api.example.com".into(),
            port: 443,
        },
    )
}

/// a, b, c and c00..c16 are Host entries; `rng` is a Range (usable too); `tun` is a Tunnel and `ver` a Verify entry (never usable here).
fn catalog() -> Catalog {
    let mut entries: Vec<CatalogEntry> = ["a", "b", "c"].iter().map(|i| host(i)).collect();
    entries.extend((0..17).map(|i| host(&format!("c{i:02}"))));
    entries.push(entry(
        "rng",
        Destination::Range {
            cidr: "192.168.58.0/24".into(),
            ports: vec![18080],
        },
    ));
    entries.push(entry(
        "tun",
        Destination::Tunnel {
            tunnel_host: "tcp-echo".into(),
            tunnel_port: 9000,
        },
    ));
    entries.push(entry(
        "ver",
        Destination::Verify {
            algorithm: "hmac_sha256".into(),
        },
    ));
    Catalog { entries }
}

fn manifest(
    name: &str,
    workload: Option<(&str, &str)>,
    credentials: &[&str],
) -> CapabilityManifest {
    CapabilityManifest {
        upstream: None,
        tools: None,
        approval_tools: Vec::new(),
        parallel_tools: Vec::new(),
        name: name.to_string(),
        image: format!("registry.example/{name}@sha256:{}", "0".repeat(64)),
        endpoint: format!("http://{name}.{NS}.svc.cluster.local:8080/mcp"),
        credentials: credentials.iter().map(|s| s.to_string()).collect(),
        user_credentials: Vec::new(),
        hooks: vec![],
        hook_config: Default::default(),
        uses: Uses::default(),
        identity_claims: None,
        workload: workload.map(|(namespace, service_account)| WorkloadDecl {
            namespace: namespace.into(),
            service_account: service_account.into(),
        }),
    }
}

/// Delegates to the real engine; can be told to fail every `authorize` (a database outage) and/or to be slow.
struct Flaky {
    inner: SqlPolicyEngine,
    fail: Arc<AtomicBool>,
    delay: Duration,
}

#[async_trait::async_trait]
impl PolicyEngine for Flaky {
    async fn authorize(&self, req: &AuthzRequest) -> anyhow::Result<Decision> {
        if !self.delay.is_zero() {
            tokio::time::sleep(self.delay).await; // injected latency IS the trigger of the slow-authorizer test
        }
        if self.fail.load(Ordering::SeqCst) {
            anyhow::bail!("simulated authorizer failure");
        }
        self.inner.authorize(req).await
    }
    async fn effective_grants(&self, p: PrincipalId) -> anyhow::Result<PermissionSet> {
        self.inner.effective_grants(p).await
    }
}

fn with_default_catalog(s: GatewayState) -> GatewayState {
    s.with_catalog(Arc::new(catalog()))
}

fn flaky(fail: Arc<AtomicBool>, delay: Duration) -> impl FnOnce(GatewayState) -> GatewayState {
    move |mut s| {
        s.policy = Arc::new(Flaky {
            inner: SqlPolicyEngine::new(s.pool.clone()),
            fail,
            delay,
        });
        with_default_catalog(s)
    }
}

struct W {
    addr: std::net::SocketAddr,
    pool: PgPool,
    ring: KeyRing,
    state: Arc<GatewayState>,
    reviewer: Arc<FakeTokenReviewer>,
    svc: Uuid,
    client: reqwest::Client,
    _g: kubeclaw_test_support::Guard,
}

async fn world_with(credentials: &[&str], tweak: impl FnOnce(GatewayState) -> GatewayState) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let ring = KeyRing::generate("k1");
    let reviewer = FakeTokenReviewer::trusting();
    let config = GatewayConfig::from_lookup(|_| None)
        .unwrap()
        .with_default_model("m");
    let state = GatewayState::try_new(
        pool.clone(),
        Arc::new(SqlPolicyEngine::new(pool.clone())),
        Some(ring.clone()),
        Arc::new(LiveTurns::default()),
        config,
        "http://127.0.0.1:1",
    )
    .unwrap()
    .with_exchange_clock(ManualClock::default().clock())
    .with_token_reviewer(reviewer.clone());
    let state = Arc::new(tweak(state));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(state.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    put_capability(&pool, &manifest("ext", Some((NS, SA)), credentials))
        .await
        .unwrap();
    let svc = svc_id(&pool, "ext").await;
    W {
        addr,
        pool,
        ring,
        state,
        reviewer,
        svc,
        client: reqwest::Client::new(),
        _g: g,
    }
}

async fn world(credentials: &[&str]) -> W {
    world_with(credentials, with_default_catalog).await
}

async fn svc_id(pool: &PgPool, cap: &str) -> Uuid {
    sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = $1"#)
        .bind(format!("svc:{cap}"))
        .fetch_one(pool)
        .await
        .unwrap()
}

fn valid_token() -> String {
    sa_token(sa_claims(NS, SA, 600))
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

fn keys(body: &Value) -> Vec<String> {
    let mut k: Vec<String> = body.as_object().unwrap().keys().cloned().collect();
    k.sort();
    k
}

type AuditRow = (String, String, Option<String>, Option<Uuid>);

impl W {
    async fn exchange(&self, token: &str) -> (u16, reqwest::header::HeaderMap, Value) {
        let r = tokio::time::timeout(
            HANG,
            self.client
                .post(format!("http://{}/v1/service-token", self.addr))
                .json(&json!({ "token": token }))
                .send(),
        )
        .await
        .expect("no hang")
        .unwrap();
        let (s, h) = (r.status().as_u16(), r.headers().clone());
        let text = r.text().await.unwrap_or_default();
        (s, h, serde_json::from_str(&text).unwrap_or(Value::Null))
    }
    async fn grant(&self, id: &str) {
        grant_role(
            &self.pool,
            "user",
            &self.svc.to_string(),
            "invoke",
            &format!("credential:{id}"),
        )
        .await;
    }
    async fn ungrant(&self, id: &str) {
        sqlx::query("DELETE FROM role_binding WHERE subject_kind = 'user' AND subject_id = $1 AND role_id IN (SELECT role_id FROM role_permission WHERE resource = $2)")
            .bind(self.svc.to_string())
            .bind(format!("credential:{id}"))
            .execute(&self.pool)
            .await
            .unwrap();
    }
    /// `(verdict, reason, via, principal)` of the audit rows for `resource`, oldest first.
    async fn audit(&self, resource: &str) -> Vec<AuditRow> {
        sqlx::query_as("SELECT verdict, reason, via, principal FROM authz_audit WHERE resource = $1 ORDER BY id")
            .bind(resource)
            .fetch_all(&self.pool)
            .await
            .unwrap()
    }
    /// The policy engine's own rows for `credential:<id>`: `(verdict, via)`.
    async fn engine_rows(&self, id: &str) -> Vec<(String, Option<String>)> {
        sqlx::query_as("SELECT verdict, via FROM authz_audit WHERE resource = $1 ORDER BY id")
            .bind(format!("credential:{id}"))
            .fetch_all(&self.pool)
            .await
            .unwrap()
    }
    async fn all_engine_rows(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource LIKE 'credential:%'")
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
    /// The credentials the exchange names (empty when no broker token came back).
    async fn creds_of(&self, token: &str) -> Vec<String> {
        let (s, _, b) = self.exchange(token).await;
        assert_eq!(s, 200, "{b}");
        match b["broker_token"].as_str() {
            Some(t) => self.ring.verify(t).unwrap().creds,
            None => vec![],
        }
    }
}

fn row(reason: &str, w: &W) -> AuditRow {
    (
        "allow".into(),
        reason.into(),
        Some(format!("workload:{NS}/{SA}")),
        Some(w.svc),
    )
}

#[tokio::test]
async fn a_granted_credential_is_minted_with_the_documented_claims_and_exp() {
    let w = world(&["a", "b"]).await;
    w.grant("a").await;
    let (s, headers, body) = w.exchange(&valid_token()).await;
    assert_eq!(s, 200, "{body}");
    assert_eq!(headers.get("cache-control").unwrap(), "no-store");
    assert_eq!(
        keys(&body),
        [
            "broker_expires_at",
            "broker_token",
            "expires_at",
            "expires_in",
            "token"
        ],
        "the five documented fields and nothing that names a withheld id"
    );
    let broker = body["broker_token"].as_str().expect("a broker token");
    let delegation = body["token"].as_str().unwrap();
    let claims = w.ring.verify(broker).unwrap();
    assert_eq!(
        claims.creds,
        vec!["a".to_string()],
        "manifest [a,b] ∩ grants [a]"
    );
    assert_eq!(claims.workload, "capability:ext");
    assert_eq!(claims.sub, w.svc.to_string());
    let expires_at = body["expires_at"].as_i64().unwrap();
    assert_eq!(
        (
            claims.exp,
            body["broker_expires_at"].as_i64().unwrap(),
            jwt_exp(delegation)
        ),
        (expires_at, expires_at, expires_at),
        "broker.exp == broker_expires_at == expires_at == delegation.exp, as exact integers"
    );
    assert!(
        w.ring.verify_delegation(broker).is_err(),
        "the broker token is not a delegation"
    );
    assert!(
        w.ring.verify(delegation).is_err(),
        "and the delegation is not a broker token"
    );
    // ONE exchange row; two engine rows with via capability:ext (the per-credential decision record).
    assert_eq!(
        w.audit("service-token:ext").await,
        vec![row("exchanged;creds=a;withheld=b:not_granted", &w)]
    );
    let via = Some("capability:ext".to_string());
    assert_eq!(
        w.engine_rows("a").await,
        vec![("allow".to_string(), via.clone())]
    );
    assert_eq!(w.engine_rows("b").await, vec![("deny".to_string(), via)]);
    // A long-lived SA token is clamped to 15 minutes for BOTH tokens.
    let long = sa_token(sa_claims(NS, SA, 3600));
    let (_, _, b2) = w.exchange(&long).await;
    let c2 = w.ring.verify(b2["broker_token"].as_str().unwrap()).unwrap();
    assert_eq!(c2.exp, b2["expires_at"].as_i64().unwrap());
    assert_eq!(jwt_exp(b2["token"].as_str().unwrap()), c2.exp);
    assert!(
        c2.exp
            <= std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64
                + 901
    );
}

#[tokio::test]
async fn a_slow_authorizer_does_not_move_the_issued_exps_past_expires_at() {
    // The window is computed AFTER step 10b (see the Plan note): a 1.1 s authorizer would otherwise push the
    // delegation's floor(mint_now + ttl) one second past the instant the response states.
    let w = world_with(
        &["a"],
        flaky(
            Arc::new(AtomicBool::new(false)),
            Duration::from_millis(1100),
        ),
    )
    .await;
    w.grant("a").await;
    let (s, _, body) = w.exchange(&valid_token()).await;
    assert_eq!(s, 200, "{body}");
    let expires_at = body["expires_at"].as_i64().unwrap();
    let claims = w
        .ring
        .verify(body["broker_token"].as_str().unwrap())
        .unwrap();
    assert_eq!(claims.exp, expires_at);
    assert_eq!(
        jwt_exp(body["token"].as_str().unwrap()),
        expires_at,
        "the delegation did not drift"
    );
}

#[tokio::test]
async fn a_manifest_without_credentials_gets_the_g6a_response_and_never_touches_the_authorizer() {
    // An authorizer that is DOWN must not matter to a capability that declares no credentials (spec §5.1).
    let w = world_with(&[], flaky(Arc::new(AtomicBool::new(true)), Duration::ZERO)).await;
    let (s, _, body) = w.exchange(&valid_token()).await;
    assert_eq!(s, 200, "{body}");
    assert_eq!(
        keys(&body),
        ["expires_at", "expires_in", "token"],
        "byte-for-byte G6a's fields"
    );
    assert_eq!(
        w.audit("service-token:ext").await,
        vec![row("exchanged", &w)]
    );
    assert_eq!(w.all_engine_rows().await, 0, "zero engine rows");
}

#[tokio::test]
async fn a_manifest_alone_confers_nothing_and_a_grant_confers_it_on_the_next_exchange() {
    let w = world(&["a", "b"]).await;
    let token = valid_token();
    let (s, _, body) = w.exchange(&token).await;
    assert_eq!(s, 200, "{body}");
    assert!(body.get("broker_token").is_none() && body.get("broker_expires_at").is_none());
    assert!(
        body["token"].is_string(),
        "the delegation is still returned"
    );
    assert_eq!(
        w.audit("service-token:ext").await,
        vec![row("exchanged;withheld=a:not_granted,b:not_granted", &w)]
    );
    assert_eq!(w.all_engine_rows().await, 2, "one deny per surviving id");
    // Positive control: the operator's grant (a role bound to svc:ext) is what changes the answer.
    w.grant("a").await;
    assert_eq!(w.creds_of(&token).await, vec!["a".to_string()]);
}

#[tokio::test]
async fn a_range_catalog_entry_is_usable() {
    let w = world(&["rng"]).await;
    w.grant("rng").await;
    assert_eq!(w.creds_of(&valid_token()).await, vec!["rng".to_string()]);
    assert_eq!(
        w.audit("service-token:ext").await,
        vec![row("exchanged;creds=rng", &w)]
    );
}

#[tokio::test]
async fn an_id_removed_from_the_catalog_after_a_successful_exchange_is_withheld_not_in_catalog() {
    let w = world(&["a", "b"]).await;
    w.grant("a").await;
    w.grant("b").await;
    assert_eq!(
        w.creds_of(&valid_token()).await,
        vec!["a".to_string(), "b".to_string()]
    );
    // The coordinator restarts with a catalog that no longer holds `a` (its catalog view is a startup copy): same
    // database, same grants, same keyring.
    let mut reduced = catalog();
    reduced.entries.retain(|e| e.id != "a");
    let config = GatewayConfig::from_lookup(|_| None)
        .unwrap()
        .with_default_model("m");
    let restarted = GatewayState::try_new(
        w.pool.clone(),
        Arc::new(SqlPolicyEngine::new(w.pool.clone())),
        Some(w.ring.clone()),
        Arc::new(LiveTurns::default()),
        config,
        "http://127.0.0.1:1",
    )
    .unwrap()
    .with_exchange_clock(ManualClock::default().clock())
    .with_token_reviewer(FakeTokenReviewer::trusting())
    .with_catalog(Arc::new(reduced));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(Arc::new(restarted));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let r = tokio::time::timeout(
        HANG,
        w.client
            .post(format!("http://{addr}/v1/service-token"))
            .json(&json!({ "token": valid_token() }))
            .send(),
    )
    .await
    .expect("no hang")
    .unwrap();
    assert_eq!(r.status().as_u16(), 200);
    let body: Value = r.json().await.unwrap();
    let creds = w
        .ring
        .verify(body["broker_token"].as_str().unwrap())
        .unwrap()
        .creds;
    assert_eq!(creds, vec!["b".to_string()]);
    let rows = w.audit("service-token:ext").await;
    assert_eq!(
        rows.last().unwrap().1,
        "exchanged;creds=b;withheld=a:not_in_catalog"
    );
}

#[tokio::test]
async fn a_cache_hit_after_the_grant_is_removed_omits_the_credential() {
    let w = world(&["a"]).await;
    w.grant("a").await;
    let token = valid_token();
    assert_eq!(w.creds_of(&token).await, vec!["a".to_string()]);
    assert_eq!(w.reviewer.calls(), 1);
    w.ungrant("a").await;
    // The SAME SA token again: served from the review cache, but the credential set is recomputed.
    assert_eq!(w.creds_of(&token).await, Vec::<String>::new());
    assert_eq!(
        w.reviewer.calls(),
        1,
        "the apiserver was not asked again: this was a cache hit"
    );
    w.grant("a").await;
    assert_eq!(
        w.creds_of(&token).await,
        vec!["a".to_string()],
        "positive control: re-granted"
    );
    assert_eq!(w.reviewer.calls(), 1);
}

#[tokio::test]
async fn an_authorizer_error_is_a_503_with_no_tokens_and_charges_nothing() {
    let fail = Arc::new(AtomicBool::new(true));
    let w = world_with(&["a", "b"], flaky(fail.clone(), Duration::ZERO)).await;
    w.grant("a").await;
    let token = valid_token();
    for i in 0..25 {
        let (s, _, body) = w.exchange(&token).await;
        assert_eq!(
            (s, gateway_code(&body.to_string()).as_str()),
            (503, "credential_check_unavailable"),
            "attempt {i}"
        );
        assert!(
            body.get("token").is_none() && body.get("broker_token").is_none(),
            "no tokens at all"
        );
    }
    assert_eq!(
        w.reviewer.calls(),
        1,
        "a retry hits the review cache: no new TokenReview"
    );
    assert!(
        w.state.exchange.success.is_empty(),
        "the success allowance was not charged"
    );
    assert!(
        w.state.exchange.failure.is_empty(),
        "nor the failure bucket"
    );
    let rows = w.audit("service-token:ext").await;
    assert_eq!(rows.len(), 25, "one verified deny row per refusal");
    assert!(rows.iter().all(|r| *r
        == (
            "deny".to_string(),
            "credential_check_unavailable".to_string(),
            Some(format!("workload:{NS}/{SA}")),
            Some(w.svc)
        )));
    // Positive control: the authorizer recovers, and the full allowance of 20 is still there (then the 21st is 429).
    fail.store(false, Ordering::SeqCst);
    for i in 0..20 {
        let (s, _, body) = w.exchange(&token).await;
        assert_eq!(s, 200, "success {i}: {body}");
        assert!(body["broker_token"].is_string());
    }
    let (s, _, body) = w.exchange(&token).await;
    assert_eq!(
        (s, gateway_code(&body.to_string()).as_str()),
        (429, "exchange_rate_limited")
    );
}

#[tokio::test]
async fn an_authz_audit_write_failure_is_a_503_with_no_tokens() {
    let w = world(&["a"]).await;
    w.grant("a").await;
    // The engine writes its row INSIDE authorize(): a failed insert is an authorizer error.
    sqlx::query("ALTER TABLE authz_audit ADD CONSTRAINT no_cred_a CHECK (resource <> 'credential:a') NOT VALID")
        .execute(&w.pool)
        .await
        .unwrap();
    let (s, _, body) = w.exchange(&valid_token()).await;
    assert_eq!(
        (s, gateway_code(&body.to_string()).as_str()),
        (503, "credential_check_unavailable")
    );
    assert!(body.get("token").is_none() && body.get("broker_token").is_none());
    assert!(w.state.exchange.success.is_empty());
    assert_eq!(
        w.audit("service-token:ext").await,
        vec![(
            "deny".into(),
            "credential_check_unavailable".into(),
            Some(format!("workload:{NS}/{SA}")),
            Some(w.svc)
        )],
        "the refusal row itself is not blocked by the constraint"
    );
    sqlx::query("ALTER TABLE authz_audit DROP CONSTRAINT no_cred_a")
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        w.creds_of(&valid_token()).await,
        vec!["a".to_string()],
        "positive control"
    );
}

#[tokio::test]
async fn an_exchange_row_audit_failure_is_a_500_with_neither_token() {
    let w = world(&["a"]).await;
    w.grant("a").await;
    sqlx::query("ALTER TABLE authz_audit ADD CONSTRAINT no_exchange CHECK (reason NOT LIKE 'exchanged%') NOT VALID")
        .execute(&w.pool)
        .await
        .unwrap();
    let (s, _, body) = w.exchange(&valid_token()).await;
    assert_eq!(
        (s, gateway_code(&body.to_string()).as_str()),
        (500, "internal_error")
    );
    assert!(
        body.get("token").is_none() && body.get("broker_token").is_none(),
        "no audit row, no token"
    );
    assert!(
        w.state.exchange.success.is_empty(),
        "and the success allowance was not spent"
    );
    sqlx::query("ALTER TABLE authz_audit DROP CONSTRAINT no_exchange")
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        w.creds_of(&valid_token()).await,
        vec!["a".to_string()],
        "positive control"
    );
}

#[tokio::test]
async fn every_withheld_reason_is_audited_and_unmintable_ids_never_reach_the_authorizer() {
    let w = world(&["a", "b", "missing", "tun", "ver"]).await;
    // Grant EVERYTHING except b: the catalog gate must still withhold missing/tun/ver.
    for id in ["a", "missing", "tun", "ver"] {
        w.grant(id).await;
    }
    assert_eq!(w.creds_of(&valid_token()).await, vec!["a".to_string()]);
    assert_eq!(
        w.audit("service-token:ext").await,
        vec![row(
            "exchanged;creds=a;withheld=b:not_granted,missing:not_in_catalog,tun:mode_not_usable,ver:mode_not_usable",
            &w
        )]
    );
    assert_eq!(w.engine_rows("a").await.len(), 1);
    assert_eq!(
        w.engine_rows("b").await.len(),
        1,
        "the not_granted id WAS asked"
    );
    for id in ["missing", "tun", "ver"] {
        assert!(
            w.engine_rows(id).await.is_empty(),
            "{id} is withheld before the authorizer (SD2)"
        );
    }
}

#[tokio::test]
async fn a_gateway_without_a_catalog_withholds_everything_not_in_catalog() {
    let w = world_with(&["a"], |s| s).await; // nobody called with_catalog
    w.grant("a").await;
    let (s, _, body) = w.exchange(&valid_token()).await;
    assert_eq!(s, 200, "{body}");
    assert!(
        body.get("broker_token").is_none(),
        "fail closed, never 'everything usable'"
    );
    assert_eq!(
        w.audit("service-token:ext").await,
        vec![row("exchanged;withheld=a:not_in_catalog", &w)]
    );
    assert_eq!(w.all_engine_rows().await, 0);
}

#[tokio::test]
async fn a_stored_manifest_over_the_cap_gets_no_token_and_no_authz_rows() {
    let names: Vec<String> = (0..17).map(|i| format!("c{i:02}")).collect();
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let w = world(&refs).await; // stored through the store, bypassing PUT's validation
    for id in &refs {
        w.grant(id).await;
    }
    let token = valid_token();
    let (s, _, body) = w.exchange(&token).await;
    assert_eq!(s, 200, "{body}");
    assert!(body.get("broker_token").is_none() && body["token"].is_string());
    assert_eq!(
        w.audit("service-token:ext").await,
        vec![row("exchanged;withheld=*:over_cap", &w)]
    );
    assert_eq!(
        w.all_engine_rows().await,
        0,
        "ZERO engine rows: the cap check precedes the authorizer"
    );
    // Positive control: trimmed to 16 (a re-put through the store), the same grants now mint a token.
    put_capability(&w.pool, &manifest("ext", Some((NS, SA)), &refs[..16]))
        .await
        .unwrap();
    let got = w.creds_of(&token).await;
    assert_eq!(got, names[..16].to_vec());
    assert_eq!(w.all_engine_rows().await, 16);
}

#[tokio::test]
async fn grant_removal_manifest_edit_disable_and_workload_removal_each_stop_the_credential() {
    let w = world(&["a", "b"]).await;
    w.grant("a").await;
    w.grant("b").await;
    let token = valid_token(); // one SA token, one TokenReview: every step below is a cache hit
    assert_eq!(w.creds_of(&token).await, ["a", "b"]);
    w.ungrant("b").await;
    assert_eq!(w.creds_of(&token).await, ["a"], "grant removed");
    put_capability(&w.pool, &manifest("ext", Some((NS, SA)), &["b"]))
        .await
        .unwrap();
    assert_eq!(
        w.creds_of(&token).await,
        Vec::<String>::new(),
        "manifest edited: a is no longer declared, b is not granted"
    );
    w.grant("b").await;
    assert_eq!(w.creds_of(&token).await, ["b"], "positive control");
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
    assert!(
        body.get("token").is_none() && body.get("broker_token").is_none(),
        "no broker token even for a cached SA token"
    );
    sqlx::query(r#"UPDATE "user" SET status = 'active' WHERE id = $1"#)
        .bind(w.svc)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(w.creds_of(&token).await, ["b"], "enabled again");
    put_capability(&w.pool, &manifest("ext", None, &["b"]))
        .await
        .unwrap();
    let (s, _, body) = w.exchange(&token).await;
    assert_eq!(
        (s, gateway_code(&body.to_string()).as_str()),
        (401, "invalid_workload_token")
    );
    assert!(
        body.get("broker_token").is_none(),
        "workload removed: refused"
    );
    assert_eq!(
        w.reviewer.calls(),
        1,
        "the whole sequence ran on one review"
    );
}

#[tokio::test]
async fn one_success_row_per_exchange_regardless_of_the_credential_count() {
    let w = world(&["a", "b", "c", "c00", "c01"]).await;
    for id in ["a", "b", "c", "c00", "c01"] {
        w.grant(id).await;
    }
    let token = valid_token();
    for _ in 0..3 {
        assert_eq!(w.creds_of(&token).await.len(), 5);
    }
    let rows = w.audit("service-token:ext").await;
    assert_eq!(rows.len(), 3, "exactly one exchange row per exchange");
    assert!(rows.iter().all(|r| r.1 == "exchanged;creds=a,b,c,c00,c01"));
    assert_eq!(
        w.all_engine_rows().await,
        15,
        "five decision rows per exchange (spec §5.4 states this volume)"
    );
}

#[tokio::test]
async fn two_capabilities_granted_the_same_credential_each_get_their_own_token() {
    let w = world(&["a"]).await;
    put_capability(
        &w.pool,
        &manifest("ext2", Some(("other-ns", "other-sa")), &["a"]),
    )
    .await
    .unwrap();
    let svc2 = svc_id(&w.pool, "ext2").await;
    w.grant("a").await;
    grant_role(&w.pool, "user", &svc2.to_string(), "invoke", "credential:a").await;
    let (_, _, b1) = w.exchange(&valid_token()).await;
    let (_, _, b2) = w
        .exchange(&sa_token(sa_claims("other-ns", "other-sa", 600)))
        .await;
    let c1 = w.ring.verify(b1["broker_token"].as_str().unwrap()).unwrap();
    let c2 = w.ring.verify(b2["broker_token"].as_str().unwrap()).unwrap();
    assert_eq!(
        (c1.workload.as_str(), c1.sub.as_str()),
        ("capability:ext", w.svc.to_string().as_str())
    );
    assert_eq!(
        (c2.workload.as_str(), c2.sub.as_str()),
        ("capability:ext2", svc2.to_string().as_str())
    );
    assert_eq!(
        (c1.creds, c2.creds),
        (vec!["a".to_string()], vec!["a".to_string()])
    );
    assert_ne!(b1["broker_token"], b2["broker_token"]);
}

#[tokio::test]
async fn neither_token_is_ever_logged() {
    let buf = common::shared_log_buf();
    let w = world(&["a"]).await;
    // The log buffer is process-global, so the positive control must be unique to THIS test: a nonce capability + SA
    // whose name appears in the success line (`capability = ...`), which no concurrent test can have produced.
    let nonce = format!("nonce_{}", Uuid::new_v4().simple()); // svc: names allow only [a-z0-9_]
    let nonce_sa = nonce.replace('_', "-");
    put_capability(&w.pool, &manifest(&nonce, Some((NS, &nonce_sa)), &["a"]))
        .await
        .unwrap();
    let nsvc = svc_id(&w.pool, &nonce).await;
    grant_role(&w.pool, "user", &nsvc.to_string(), "invoke", "credential:a").await;
    let (s, _, body) = w.exchange(&sa_token(sa_claims(NS, &nonce_sa, 600))).await;
    assert_eq!(s, 200, "{body}");
    let logs = String::from_utf8_lossy(&buf.lock().unwrap()).to_string();
    assert!(
        logs.lines()
            .any(|l| l.contains("workload token exchanged") && l.contains(&nonce)),
        "positive control: THIS test's success line (carrying its nonce) was logged"
    );
    for t in [
        body["broker_token"].as_str().unwrap(),
        body["token"].as_str().unwrap(),
    ] {
        assert!(!logs.contains(t), "a token reached the logs");
        assert!(
            !logs.contains(t.split('.').nth(1).unwrap()),
            "a token payload reached the logs"
        );
    }
}

/// `main` must hand the gateway the catalog it loaded (SD3). A gateway built without `with_catalog` withholds every
/// declared credential `not_in_catalog` and nothing fails loudly, so this is pinned at the source. (The e2e proves it
/// end to end against a real cluster; this guard fails the build in seconds.)
#[test]
fn main_wires_the_startup_catalog_into_the_gateway() {
    let main = include_str!("../src/bin/kubeclaw-coordinator.rs");
    let at = main
        .find("GatewayState::try_new(")
        .expect("main builds the gateway state");
    // The `let gateway_state = Arc::new( ... );` statement closes with this line.
    let end = at + main[at..].find("\n    );\n").expect("the statement ends");
    let chain = &main[at..end];
    assert!(
        chain.contains(".with_catalog(Arc::new(catalog.clone()))"),
        "the gateway builder chain must call .with_catalog(Arc::new(catalog.clone())): {chain}"
    );
}

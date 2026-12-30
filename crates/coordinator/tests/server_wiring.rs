//! The startup wiring (`server::build_wiring`), observed through behaviour: each test builds a `Wiring` over its own testcontainers
//! Postgres with the three fakes (`FakeJobRunner`, `FakeTokenReviewer`, `FakeLlm`) and no listener of `serve`. These replace the
//! source-text tests that used to read the binary's text (docs/specs/2026-11-30-v2-god-module-split.md section 5, the W rows).
//! Row numbers in the test docs are the rows of that table.

mod common;
#[path = "common/server_world.rs"]
mod server_world;

use common::{
    gateway_code, grant_both, grant_role, insert_channel, insert_user, sa_claims, sa_token,
    seed_capability_with_uses, turn_ctx,
};
use kubeclaw_broker::{
    Catalog, CatalogEntry, CredentialPosition, DelegationClaims, DelegationMode, Destination,
    SecretRef,
};
use kubeclaw_coordinator::config::AdminOidcConfig;
use kubeclaw_coordinator::gateway::token_review::{
    FakeTokenReviewer, ReviewOutcome, TokenReviewer,
};
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::output_rules::{Filtered, OutputRules, Shape};
use kubeclaw_coordinator::server::Wiring;
use kubeclaw_store::registry::{put_capability, CapabilityManifest, Uses, WorkloadDecl};
use kubeclaw_store::tool_output_rule::{put, Matcher, NewRule};
use serde_json::{json, Value};
use server_world::{config, serve_gateway_http, wiring, wiring_with_llm};
use sqlx::PgPool;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

const NS: &str = "acme-docs";
const SA: &str = "docs-index";
const HANG: Duration = Duration::from_secs(30);

fn trusting() -> Arc<dyn TokenReviewer> {
    FakeTokenReviewer::trusting()
}

fn manifest(name: &str, credentials: &[&str]) -> CapabilityManifest {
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
        workload: Some(WorkloadDecl {
            namespace: NS.into(),
            service_account: SA.into(),
        }),
        tool_timeouts: Default::default(),
    }
}

async fn exchange(addr: std::net::SocketAddr, token: &str) -> (u16, Value) {
    let r = tokio::time::timeout(
        HANG,
        reqwest::Client::new()
            .post(format!("http://{addr}/v1/service-token"))
            .json(&json!({ "token": token }))
            .send(),
    )
    .await
    .expect("no hang")
    .unwrap();
    let status = r.status().as_u16();
    let text = r.text().await.unwrap_or_default();
    (status, serde_json::from_str(&text).unwrap_or(Value::Null))
}

fn builtin_names(w: &Wiring) -> Vec<&'static str> {
    w.deps.builtins.iter().map(|b| b.name()).collect()
}

// ------------------------------------------------------------------------------------------------ row 1

/// Row 1 (`main_wires_the_token_reviewer_and_the_kubeclaw_namespace`): the gateway authenticates a workload token through the reviewer
/// that was passed in (a token it accepts exchanges, one it rejects is a 401, and it was asked about both), and the admin state
/// carries the configured namespace.
#[tokio::test]
async fn row1_the_gateway_uses_the_configured_token_reviewer_and_admin_knows_the_namespace() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let good = sa_token(sa_claims(NS, SA, 600));
    let mut other = sa_claims(NS, SA, 600);
    other["jti"] = json!("a-token-the-apiserver-does-not-know");
    let other = sa_token(other);
    let reviewer = FakeTokenReviewer::new({
        let good = good.clone();
        move |token| {
            Ok(if token == good {
                ReviewOutcome::pod_bound(&format!("system:serviceaccount:{NS}:{SA}"))
            } else {
                ReviewOutcome::default()
            })
        }
    });
    let mut cfg = config();
    cfg.namespace = "acme-core".to_string();
    let w = wiring(pool.clone(), cfg, Catalog::default(), reviewer.clone())
        .await
        .unwrap();
    put_capability(&pool, &manifest("ext", &[])).await.unwrap();
    let addr = serve_gateway_http(&w).await;

    let (status, body) = exchange(addr, &good).await;
    assert_eq!(status, 200, "{body}");
    assert!(body["token"].is_string(), "{body}");
    let (status, body) = exchange(addr, &other).await;
    assert_eq!(status, 401, "{body}");
    assert_eq!(
        reviewer.calls(),
        2,
        "both tokens were put to the reviewer the wiring was given"
    );

    assert_eq!(w.admin_state.kubeclaw_namespace, "acme-core");
    assert_ne!(
        w.admin_state.kubeclaw_namespace,
        kubeclaw_coordinator::admin::DEFAULT_KUBECLAW_NAMESPACE,
        "not the default by coincidence"
    );
}

/// The two environment ceilings of long-running tools reach every holder: the turn control, the gateway and the admin state read the call
/// timeout maximum, and the run limits and the admin profile check read the iteration maximum.
#[tokio::test]
async fn the_call_timeout_and_iteration_ceilings_reach_every_holder() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let mut cfg = config();
    cfg.capability_tool_timeout_max_seconds = 777;
    cfg.agent_max_iterations = 41;
    let w = wiring(pool, cfg, Catalog::default(), trusting())
        .await
        .unwrap();
    let ceiling = Duration::from_secs(777);
    assert_eq!(w.turn_control.capability_tool_timeout_max(), ceiling);
    assert_eq!(w.gateway_state.capability_tool_timeout_max(), ceiling);
    assert_eq!(w.admin_state.capability_tool_timeout_max_seconds, 777);
    assert_eq!(w.turn_control.agent_run_limits().max_iterations, 41);
    assert_eq!(w.admin_state.agent_limits.max_iterations, 41);
}

/// HA-D7: recovery's `ClaimPolicy` and the singleton duties use the one lock probe the wiring built (no second probe connection).
#[tokio::test]
async fn recovery_and_singletons_share_one_probe() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let w = wiring(pool, config(), Catalog::default(), trusting())
        .await
        .unwrap();
    let singletons = w.deps.background.singletons();
    assert!(singletons.gate().is_leader() && !singletons.is_active());
    // The Recovery `serve` runs (built by the same function `start_recovery` calls), not a policy the test builds itself.
    let recovery = kubeclaw_coordinator::server::build_recovery(&w);
    assert!(Arc::ptr_eq(&recovery.claims.probe, singletons.probe()));
}

// ------------------------------------------------------------------------------------------------ row 2, row 12

/// Row 2 (builtins half): the task tools are registered. The loops half is in `server_serve.rs`.
#[tokio::test]
async fn row2_the_task_builtins_are_registered() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let w = wiring(pool, config(), Catalog::default(), trusting())
        .await
        .unwrap();
    let names = builtin_names(&w);
    for tool in [
        kubeclaw_coordinator::task::tools::LIST_TASKS_TOOL,
        kubeclaw_coordinator::task::tools::CANCEL_TASK_TOOL,
        kubeclaw_coordinator::task::tools::JOIN_TASKS_TOOL,
    ] {
        assert!(names.contains(&tool), "{tool} missing from {names:?}");
    }
    assert_eq!(
        [
            kubeclaw_coordinator::task::tools::LIST_TASKS_TOOL,
            kubeclaw_coordinator::task::tools::CANCEL_TASK_TOOL,
            kubeclaw_coordinator::task::tools::JOIN_TASKS_TOOL
        ],
        [
            "kubeclaw/list_tasks",
            "kubeclaw/cancel_task",
            "kubeclaw/join_tasks"
        ]
    );
}

/// Row 12 (builtins half): the link-device tool is registered, and its name is the documented one (this assertion was lost with the
/// deleted `device_identity` test). The link-code pruner half is in `server_serve.rs`.
#[tokio::test]
async fn row12_the_link_device_builtin_is_registered_and_its_name_is_pinned() {
    assert_eq!(
        kubeclaw_coordinator::identity_link::LINK_DEVICE_TOOL,
        "kubeclaw/link_device"
    );
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let w = wiring(pool, config(), Catalog::default(), trusting())
        .await
        .unwrap();
    let names = builtin_names(&w);
    assert!(
        names.contains(&kubeclaw_coordinator::identity_link::LINK_DEVICE_TOOL),
        "{names:?}"
    );
    assert_eq!(
        names
            .iter()
            .filter(|n| **n == "kubeclaw/link_device")
            .count(),
        1,
        "registered once"
    );
}

// ------------------------------------------------------------------------------------------------ row 3

/// Row 3 (`main_wires_the_roster_member_source`): the member source of the admin state (the activity API's) is the roster with
/// `roster_max_age` from the config: a roster reported longer ago than that grants nothing, a fresher one does.
/// Substitution: the stated "gateway member source" is `AdminState::member_source` (the gateway has none).
#[tokio::test]
async fn row3_the_member_source_is_the_roster_with_the_configured_max_age() {
    use kubeclaw_store::conversation::{claim_or_load, record_kind, Claimed, ConversationId};
    use kubeclaw_store::PrincipalId;
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    kubeclaw_test_support::fixtures::insert_channel(&pool, "sig", "adapter_attested").await;
    sqlx::query("UPDATE channel_instance SET group_policy = 'members' WHERE id = 'sig'")
        .execute(&pool)
        .await
        .unwrap();
    let owner = kubeclaw_test_support::fixtures::insert_user(&pool, "owner", None, "active").await;
    let member =
        kubeclaw_test_support::fixtures::insert_user(&pool, "member", None, "active").await;
    let Claimed::Owned(row) = claim_or_load(&pool, "sig", "group-1", owner, false)
        .await
        .unwrap()
    else {
        panic!("conversation")
    };
    record_kind(&pool, ConversationId(row.id.0), 2)
        .await
        .unwrap();
    kubeclaw_store::roster::replace_roster(&pool, "sig", "group-1", &[member])
        .await
        .unwrap();

    let mut cfg = config();
    cfg.roster_max_age = Duration::from_secs(300);
    let w = wiring(pool.clone(), cfg, Catalog::default(), trusting())
        .await
        .unwrap();
    let source = w.admin_state.member_source.clone();
    let age = |secs: f64| {
        let pool = pool.clone();
        let conv = row.id.0;
        async move {
            sqlx::query("UPDATE conversation SET roster_reported_at = now() - make_interval(secs => $2) WHERE id = $1")
                .bind(conv)
                .bind(secs)
                .execute(&pool)
                .await
                .unwrap();
        }
    };

    age(100.0).await;
    assert_eq!(
        source.members_of(PrincipalId(member)).await.unwrap(),
        [row.id.0].into_iter().collect(),
        "fresh: a member"
    );
    age(600.0).await;
    assert!(
        source
            .members_of(PrincipalId(member))
            .await
            .unwrap()
            .is_empty(),
        "600 s old against the configured 300 s: stale"
    );
    age(100.0).await;
    assert_eq!(
        source.members_of(PrincipalId(member)).await.unwrap().len(),
        1,
        "fresh again: the staleness is the age, not the data"
    );
}

// ------------------------------------------------------------------------------------------------ row 4

const SECRET: &str = "sk-live-abc123def456";

async fn assert_redacts(rules: &OutputRules, who: &str) {
    let a = rules
        .apply(
            Value::String(format!("token {SECRET} end")),
            Shape::Plain,
            None,
        )
        .await;
    let text = a.value.as_str().unwrap_or_default().to_string();
    assert_eq!(a.filtered, Filtered::Redacted, "{who}: {text}");
    assert!(
        text.contains("[redacted: Key]") && !text.contains(SECRET),
        "{who}: {text}"
    );
}

/// Row 4 (`main_wires_output_rules`, W half): a rule stored BEFORE `build_wiring` is in force in the one handle that turn control, the
/// background jobs and the gateway all hold. Substitution: the consumers' own handles are applied directly (through their pub or
/// test accessors) instead of driving a turn result, a background-job result and a capability task completion end to end; each handle
/// is also the `Arc` of `Wiring::output_rules`.
#[tokio::test]
async fn row4_a_stored_rule_is_loaded_before_wiring_and_shared_by_all_three_consumers() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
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
            apply_to_nested: false,
        },
    )
    .await
    .unwrap();
    let w = wiring(pool, config(), Catalog::default(), trusting())
        .await
        .unwrap();
    // Control: a wiring over an empty table filters nothing, so the assertions below are about the stored row.
    assert_redacts(&w.output_rules, "the process handle").await;
    assert!(
        Arc::ptr_eq(w.turn_control.output_rules(), &w.output_rules),
        "turn control"
    );
    assert_redacts(w.turn_control.output_rules(), "turn control").await;
    assert!(
        Arc::ptr_eq(&w.deps.background.output_rules_handle(), &w.output_rules),
        "background jobs"
    );
    assert_redacts(&w.deps.background.output_rules_handle(), "background jobs").await;
    let gateway = w.gateway_state.output_rules_handle();
    assert!(Arc::ptr_eq(&gateway, &w.output_rules), "gateway");
    assert_redacts(&gateway, "gateway").await;
    let (pool2, _g2) = kubeclaw_test_support::fresh_db().await;
    let empty = wiring(pool2, config(), Catalog::default(), trusting())
        .await
        .unwrap();
    let a = empty
        .output_rules
        .apply(Value::String(SECRET.into()), Shape::Plain, None)
        .await;
    assert_eq!(
        a.filtered,
        Filtered::None,
        "no stored rule, nothing filtered"
    );
}

// ------------------------------------------------------------------------------------------------ row 6

/// The delegation of a capability's turn call and the world it needs: a user, a channel, the capability `echo` that declares the
/// `general` agent, the grants, and a live turn registered in the wiring's own set.
struct AgentWorld {
    token: Box<dyn Fn() -> String>,
    _turn: kubeclaw_coordinator::turn::live::LiveTurnGuard,
}

async fn agent_world(pool: &PgPool, w: &Wiring) -> AgentWorld {
    const CHAN: &str = "chan-a";
    const VIA: &str = "capability:echo";
    let principal = insert_user(pool, "ann").await;
    insert_channel(pool, CHAN).await;
    for r in ["tool:kubeclaw/run_agent", "agent:general"] {
        grant_both(pool, &principal, CHAN, r).await;
    }
    seed_capability_with_uses(
        pool,
        "echo",
        "http://echo.test/mcp",
        json!({"agents": ["general"]}),
    )
    .await;
    let ctx = turn_ctx(pool, principal, CHAN, "thread-1").await;
    let turn = w
        .live_turns
        .register(&ctx.turn_id.0, ctx.principal, 0, 4)
        .unwrap();
    let ring = w.keyring.clone();
    let claims = DelegationClaims {
        tree: None,
        cid: Some(DelegationClaims::test_turn_cid()),
        agent_run: None,
        guard_hops: None,
        sub: principal.0.to_string(),
        via: VIA.into(),
        mode: DelegationMode::Turn,
        turn_id: Some(ctx.turn_id.0.clone()),
        channel_instance: Some(CHAN.into()),
        conversation_ref: Some("thread-1".into()),
        depth: 1,
        epoch: None,
        task_id: None,
        scope: kubeclaw_broker::ScopeClaim::Unscoped,
    };
    let live = w.live_turns.clone();
    AgentWorld {
        token: Box::new(move || {
            let mut claims = claims.clone();
            common::bind_call(&live, &mut claims);
            ring.mint_delegation(&claims, Duration::from_secs(120))
                .unwrap()
        }),
        _turn: turn,
    }
}

async fn post_agent_run(addr: std::net::SocketAddr, token: &str) -> (u16, String) {
    let r = reqwest::Client::new()
        .post(format!("http://{addr}/v1/agent-runs"))
        .header("x-kubeclaw-delegation", token)
        .json(&json!({"profile": "general", "task": "go"}))
        .send()
        .await
        .unwrap();
    (r.status().as_u16(), r.text().await.unwrap_or_default())
}

/// Row 6 (`main_builds_the_agent_launcher_after_deps_and_sets_it_before_the_gateway_serves`): one `LiveTurns` in the turn deps, the
/// gateway and the `Wiring`; and a gateway `POST /v1/agent-runs` made AFTER `build_wiring` returned (the test holds only the `Wiring`)
/// is not answered `agent_runs_unavailable`. This is the test that would have caught the T3a bug in which `build_wiring` dropped the only
/// strong `Arc` of the launcher. Dropping the `Wiring` then makes the gateway answer unavailable: the ownership contract.
#[tokio::test]
async fn row6_one_live_turn_set_and_the_gateway_agent_runs_are_available_while_the_wiring_lives() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let reply = vec![
        StreamEvent::TextDelta("DONE".into()),
        StreamEvent::End {
            stop_reason: "end_turn".into(),
        },
    ];
    let w = wiring_with_llm(
        pool.clone(),
        config(),
        Catalog::default(),
        trusting(),
        Arc::new(FakeLlm::scripted(vec![reply])),
    )
    .await
    .unwrap();
    assert!(
        Arc::ptr_eq(&w.deps.live_turns, &w.gateway_state.live_turns),
        "deps and gateway share one live-turn set"
    );
    assert!(
        Arc::ptr_eq(&w.live_turns, &w.gateway_state.live_turns),
        "so does the Wiring's handle"
    );
    let addr = serve_gateway_http(&w).await;
    let world = agent_world(&pool, &w).await;

    // The only owner of the launcher is `w`: the gateway holds a Weak.
    let (status, body) = post_agent_run(addr, &(world.token)()).await;
    assert_ne!(
        gateway_code(&body),
        "agent_runs_unavailable",
        "{status}: {body}"
    );
    assert_ne!(status, 503, "{body}");
    assert_eq!(
        status, 200,
        "the run started and finished against the fake model: {body}"
    );

    // The ownership contract: the launcher lives exactly as long as the Wiring.
    drop(w);
    let (status, body) = post_agent_run(addr, &(world.token)()).await;
    assert_eq!(
        (status, gateway_code(&body).as_str()),
        (503, "agent_runs_unavailable"),
        "{body}"
    );
}

// ------------------------------------------------------------------------------------------------ row 9

/// Row 9 (`main_loads_capability_health_wires_it_and_spawns_the_prober`, W half): ONE health handle serves the admin state, the gateway
/// state, the turn deps and `Wiring::health`: three failures recorded through the admin state's handle trip the breaker everywhere.
/// The prober half is in `server_serve.rs`.
#[tokio::test]
async fn row9_one_capability_health_handle_is_shared_by_admin_gateway_and_turns() {
    use kubeclaw_coordinator::capability::health::Observation;
    use kubeclaw_coordinator::capability::ErrorClass;
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let w = wiring(pool, config(), Catalog::default(), trusting())
        .await
        .unwrap();
    for health in [
        &w.admin_state.health,
        &w.gateway_state.health,
        &w.deps.health,
        &w.health,
    ] {
        assert!(!health.is_unreachable("cap-x"), "healthy to begin with");
    }
    for _ in 0..kubeclaw_coordinator::capability::health::UNREACHABLE_AFTER {
        w.admin_state.health.record(
            "cap-x",
            0,
            Observation::Failure(ErrorClass::ConnectRefused, None),
        );
    }
    assert!(
        w.admin_state.health.is_unreachable("cap-x"),
        "tripped through the admin state"
    );
    assert!(
        w.gateway_state.health.is_unreachable("cap-x"),
        "visible through the gateway state"
    );
    assert!(w.deps.health.is_unreachable("cap-x"), "and the turn deps");
    assert!(w.health.is_unreachable("cap-x"), "and the Wiring");
    assert!(
        !w.gateway_state.health.is_unreachable("cap-y"),
        "only that capability"
    );
}

// ------------------------------------------------------------------------------------------------ row 11

fn host_entry(id: &str) -> CatalogEntry {
    CatalogEntry {
        requests: None,
        websocket: false,
        id: id.to_string(),
        destination: Destination::Host {
            host: "api.example.com".into(),
            port: 443,
        },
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

/// Row 11 (`main_wires_the_startup_catalog_into_the_gateway`): a capability credential that the startup catalog declares is minted into
/// the broker token by the exchange and is not withheld `not_in_catalog`; one the catalog lacks is.
#[tokio::test]
async fn row11_a_credential_in_the_startup_catalog_is_not_withheld_by_the_gateway() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let w = wiring(
        pool.clone(),
        config(),
        Catalog {
            entries: vec![host_entry("a")],
        },
        trusting(),
    )
    .await
    .unwrap();
    put_capability(&pool, &manifest("ext", &["a", "zzz"]))
        .await
        .unwrap();
    let svc: Uuid = sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = 'svc:ext'"#)
        .fetch_one(&pool)
        .await
        .unwrap();
    grant_role(&pool, "user", &svc.to_string(), "invoke", "credential:a").await;
    grant_role(&pool, "user", &svc.to_string(), "invoke", "credential:zzz").await;
    let addr = serve_gateway_http(&w).await;
    let (status, body) = exchange(addr, &sa_token(sa_claims(NS, SA, 600))).await;
    assert_eq!(status, 200, "{body}");
    let broker = w
        .keyring
        .verify(body["broker_token"].as_str().expect("a broker token"))
        .unwrap();
    assert_eq!(
        broker.creds,
        vec!["a".to_string()],
        "the catalog's credential is minted, the unknown one is not"
    );
    let reason: String = sqlx::query_scalar(
        "SELECT reason FROM authz_audit WHERE resource = 'service-token:ext' ORDER BY id LIMIT 1",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(reason, "exchanged;creds=a;withheld=zzz:not_in_catalog");
}

// ------------------------------------------------------------------------------------------------ row 13

/// Row 13 (the `TurnControl::from_config(&config)` needle): the turn control is built from the config, with a non-default tool
/// concurrency so a forgotten `from_config` cannot pass, and it is the one the turn deps and the admin state hold.
#[tokio::test]
async fn row13_the_turn_control_is_built_from_the_config() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let mut cfg = config();
    let default = cfg.turn_tool_concurrency;
    cfg.turn_tool_concurrency = default + 2;
    let w = wiring(pool, cfg, Catalog::default(), trusting())
        .await
        .unwrap();
    assert_eq!(w.turn_control.tool_concurrency(), default + 2);
    assert!(Arc::ptr_eq(&w.deps.turn_control, &w.turn_control));
    assert!(Arc::ptr_eq(&w.admin_state.turns, &w.turn_control));
}

// ------------------------------------------------------------------------------------------------ row 14

const ISSUER: &str = "https://idp.example.com";
const CHANNEL_AUDIENCE: &str = "kubeclaw-web";
const ADMIN_AUDIENCE: &str = "kubeclaw-admin";

fn oidc_token(private: &rsa::RsaPrivateKey, audience: &str) -> String {
    oidc_token_for(private, ISSUER, audience)
}

fn oidc_token_for(private: &rsa::RsaPrivateKey, issuer: &str, audience: &str) -> String {
    use rsa::pkcs1::{EncodeRsaPrivateKey, LineEnding};
    let pem = private.to_pkcs1_pem(LineEnding::LF).expect("pem");
    let key = jsonwebtoken::EncodingKey::from_rsa_pem(pem.as_bytes()).expect("key");
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
    header.kid = Some("kid-a".into());
    let exp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 3600;
    jsonwebtoken::encode(
        &header,
        &json!({"iss": issuer, "sub": "root", "aud": audience, "exp": exp}),
        &key,
    )
    .expect("sign")
}

async fn jwks_server(public: &rsa::RsaPublicKey) -> (wiremock::MockServer, String) {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    use rsa::traits::PublicKeyParts;
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/jwks.json"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
            "keys": [{"kty":"RSA","use":"sig","alg":"RS256","kid":"kid-a",
                "n": URL_SAFE_NO_PAD.encode(public.n().to_bytes_be()),
                "e": URL_SAFE_NO_PAD.encode(public.e().to_bytes_be())}]
        })))
        .mount(&server)
        .await;
    let url = format!("{}/jwks.json", server.uri());
    (server, url)
}

async fn admin_login(w: &Wiring, token: &str) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = kubeclaw_coordinator::admin_router(w.admin_state.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    reqwest::Client::new()
        .post(format!("http://{addr}/v1/session"))
        .json(&json!({"type": "oidc", "id_token": token}))
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

/// Row 14 (the config-before-OIDC needle): the verifiers are built from the CONFIG that was passed in (never the process
/// environment, which has none of these set). The channel verifier takes the channel audience; the admin login takes only the admin
/// audience; with no admin OIDC values the admin surface accepts no OIDC login at all, even for a token of the channel audience.
#[tokio::test]
async fn row14_oidc_verifiers_come_from_the_config_and_the_admin_one_only_from_the_admin_values() {
    let private = rsa::RsaPrivateKey::new(&mut rand::thread_rng(), 2048).unwrap();
    let (_jwks, jwks_url) = jwks_server(&private.to_public_key()).await;
    let channel_token = oidc_token(&private, CHANNEL_AUDIENCE);
    let admin_token = oidc_token(&private, ADMIN_AUDIENCE);

    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let mut cfg = config();
    cfg.oidc_issuer = Some(ISSUER.into());
    cfg.oidc_audience = Some(CHANNEL_AUDIENCE.into());
    cfg.broker_oidc_jwks_url = Some(jwks_url.clone());
    cfg.admin_oidc = Some(AdminOidcConfig {
        issuer: ISSUER.into(),
        audience: ADMIN_AUDIENCE.into(),
        jwks_url: jwks_url.clone(),
    });
    let w = wiring(pool, cfg.clone(), Catalog::default(), trusting())
        .await
        .unwrap();
    assert!(
        w.admin_state.channel_verifiers.oidc,
        "the channel verifier is reported as wired"
    );
    let channel = w.deps.oidc.as_ref().expect("a channel verifier");
    assert!(
        channel.verify(&channel_token).await.is_ok(),
        "the channel verifier takes the configured channel audience"
    );
    assert!(
        channel.verify(&admin_token).await.is_err(),
        "and not the admin audience"
    );
    assert_eq!(w.deps.admin_oidc_audience.as_deref(), Some(ADMIN_AUDIENCE));
    assert_eq!(
        w.admin_state.admin_oidc_audience.as_deref(),
        Some(ADMIN_AUDIENCE)
    );
    assert_eq!(
        admin_login(&w, &admin_token).await,
        201,
        "the admin audience logs in to the admin surface"
    );
    assert_eq!(
        admin_login(&w, &channel_token).await,
        401,
        "a channel token is not an admin login"
    );

    // No admin values: the channel verifier is still wired from its own values, but the admin surface takes no OIDC login.
    let (pool, _g2) = kubeclaw_test_support::fresh_db().await;
    cfg.admin_oidc = None;
    let w = wiring(pool, cfg, Catalog::default(), trusting())
        .await
        .unwrap();
    assert!(w.deps.oidc.is_some());
    assert_eq!(w.deps.admin_oidc_audience, None);
    // 501: the admin surface has no OIDC authenticator at all (not a rejected token).
    assert_eq!(
        admin_login(&w, &channel_token).await,
        501,
        "no admin OIDC configured: refused"
    );
    assert_eq!(
        admin_login(&w, &admin_token).await,
        501,
        "no admin OIDC configured: refused"
    );
}

// ------------------------------------------------------------------------------------------------ row 15

/// Row 15 (`MAX_LARGE_READS` / `.with_large_reads(` needles): one large-read limiter, with `MAX_LARGE_READS` permits, shared by the
/// blob listener's state and the gateway's. Substitution: `TurnDeps` has no large-read limiter (the stated "turn deps" is the
/// blob state). The documented number is asserted against the code constant, not against any source text.
#[tokio::test]
async fn row15_one_large_read_limiter_is_shared_by_the_blob_and_gateway_states() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let w = wiring(pool, config(), Catalog::default(), trusting())
        .await
        .unwrap();
    assert!(
        Arc::ptr_eq(&w.large_reads, &w.gateway_state.large_reads),
        "gateway"
    );
    assert!(
        Arc::ptr_eq(&w.large_reads, &w.blob_state.large_reads),
        "blob"
    );
    assert_eq!(
        w.large_reads.available_permits(),
        kubeclaw_coordinator::blob::MAX_LARGE_READS
    );
    let install = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/INSTALL.md"
    ))
    .unwrap();
    let install: String = install.split_whitespace().collect::<Vec<_>>().join(" ");
    let documented = format!(
        "at most {} large reads run at once",
        kubeclaw_coordinator::blob::MAX_LARGE_READS
    );
    assert!(
        install.contains(&documented),
        "docs/INSTALL.md must say \"{documented}\""
    );
}

/// The restart policy is set from the config in production (`TurnControl::from_config`): non-default values, so a forgotten
/// `set_restart_policy` in `from_config`, or a wiring that builds the registry some other way, cannot pass by coincidence.
#[tokio::test]
async fn the_restart_policy_comes_from_the_config_through_from_config_and_the_wiring() {
    use kubeclaw_coordinator::turn::control::{RestartPolicy, TurnControl};
    let mut cfg = config();
    cfg.turn_recovery_max_age_secs = 301;
    cfg.turn_max_resumes = 7;
    cfg.turn_resume_max_age_secs = 1234;
    let want = RestartPolicy {
        recovery_max_age: Duration::from_secs(301),
        max_resumes: 7,
        resume_max_age: Duration::from_secs(1234),
    };
    assert_eq!(TurnControl::from_config(&cfg).restart_policy(), want);
    assert_ne!(want, RestartPolicy::default());

    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let w = wiring(pool, cfg, Catalog::default(), trusting())
        .await
        .unwrap();
    assert_eq!(
        w.turn_control.restart_policy(),
        want,
        "the production wiring builds the registry with from_config"
    );
}

// ------------------------------------------------------------------------------------------------ override issuers

/// The install issuer and the admin login issuer from the CONFIG reach both holders of the channel override rules: the admin state
/// (a PUT naming either is a 400) and the turn deps (a stored override that names either is refused at verify time and counted).
/// A dropped wiring line would leave the rules open (an empty reserved list refuses nothing), so this builds both through
/// `build_wiring` from a config with `oidc_issuer` and `admin_oidc`.
#[tokio::test]
async fn the_configured_issuers_are_reserved_for_channel_overrides_in_admin_and_turn_wiring() {
    use kubeclaw_proto::channel::channel_msg::Payload as Out;
    use kubeclaw_proto::channel::channel_service_server::ChannelServiceServer;
    use kubeclaw_proto::channel::{
        channel_msg, coordinator_msg, ChannelMsg, Features, Inbound, Register,
    };
    const ADMIN_ISSUER: &str = "https://admin-idp.example.com";
    let private = rsa::RsaPrivateKey::new(&mut rand::thread_rng(), 2048).unwrap();
    let (_jwks, jwks_url) = jwks_server(&private.to_public_key()).await;
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let mut cfg = config();
    cfg.oidc_issuer = Some(ISSUER.into());
    cfg.oidc_audience = Some(CHANNEL_AUDIENCE.into());
    cfg.broker_oidc_jwks_url = Some(jwks_url.clone());
    cfg.admin_oidc = Some(AdminOidcConfig {
        issuer: ADMIN_ISSUER.into(),
        audience: ADMIN_AUDIENCE.into(),
        jwks_url: jwks_url.clone(),
    });
    let w = wiring(pool.clone(), cfg, Catalog::default(), trusting())
        .await
        .unwrap();
    assert_eq!(
        w.admin_state.reserved_oidc_issuers,
        kubeclaw_coordinator::oidc_issuer::reserved_issuers(Some(ISSUER), Some(ADMIN_ISSUER))
    );
    assert_eq!(
        w.deps.reserved_oidc_issuers,
        w.admin_state.reserved_oidc_issuers
    );

    // Admin side: an OIDC admin login, granted the two grants, PUTs an override that names an install-owned issuer.
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features) \
         VALUES ('web', $1, 'brokered', 'oidc_jwt', '{}'::jsonb)",
    )
    .bind(format!("ghcr.io/x/web@sha256:{}", "0".repeat(64)))
    .execute(&pool)
    .await
    .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let admin_addr = listener.local_addr().unwrap();
    let app = kubeclaw_coordinator::admin_router(w.admin_state.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let http = reqwest::Client::new();
    let login: Value = http
        .post(format!("http://{admin_addr}/v1/session"))
        .json(&json!({"type": "oidc", "id_token": oidc_token_for(&private, ADMIN_ISSUER, ADMIN_AUDIENCE)}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let token = login["token"].as_str().expect("admin session").to_string();
    let admin: Uuid = sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username LIKE 'oidc:%'"#)
        .fetch_one(&pool)
        .await
        .unwrap();
    let role: Uuid = sqlx::query_scalar(
        "INSERT INTO role (id, name) VALUES (gen_random_uuid(), 'ops') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    for res in ["admin:channel_instances", "admin:roles"] {
        sqlx::query(
            "INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'admin', $2)",
        )
        .bind(role)
        .bind(res)
        .execute(&pool)
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'user', $2)",
    )
    .bind(role)
    .bind(admin.to_string())
    .execute(&pool)
    .await
    .unwrap();
    let put = |issuer: &str| {
        let body = json!({"id": "inst", "type": "web", "config": {},
            "oidc": {"issuer": issuer, "audience": "tenant", "jwks_url": "https://idp.other.example/jwks"}});
        let (http, token) = (http.clone(), token.clone());
        async move {
            let r = http
                .put(format!("http://{admin_addr}/admin/channel-instances/inst"))
                .bearer_auth(token)
                .json(&body)
                .send()
                .await
                .unwrap();
            (
                r.status().as_u16(),
                r.json::<Value>().await.unwrap_or(Value::Null),
            )
        }
    };
    for issuer in [ISSUER, "https://IDP.example.com/", ADMIN_ISSUER] {
        let (status, body) = put(issuer).await;
        assert_eq!(
            (status, body["code"].as_str()),
            (400, Some("invalid_oidc")),
            "{issuer}: {body}"
        );
    }
    assert_eq!(
        put("https://tenant-idp.example").await.0,
        201,
        "positive control: a distinct issuer is accepted"
    );

    // Turn side: a stored override naming the install issuer (written past the PUT rules) is refused when a token arrives.
    let credential = "cred-wiring";
    sqlx::query(
        "INSERT INTO channel_instance (id, type, config, credential_ref, oidc) VALUES ('stale', 'web', '{}'::jsonb, $1, $2)",
    )
    .bind(kubeclaw_store::registry::hash_credential(credential))
    .bind(json!({"issuer": ISSUER, "audience": "tenant", "jwks_url": "https://idp.other.example/jwks"}))
    .execute(&pool)
    .await
    .unwrap();
    let service = kubeclaw_coordinator::channel::ChannelServiceImpl::new(
        w.registry.clone(),
        w.deps.clone(),
        w.sink.clone(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let chan_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(ChannelServiceServer::new(service))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
            .await
            .unwrap()
    });
    let mut client =
        kubeclaw_proto::channel::channel_service_client::ChannelServiceClient::connect(format!(
            "http://{chan_addr}"
        ))
        .await
        .unwrap();
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    tx.send(ChannelMsg {
        payload: Some(Out::Register(Register {
            instance_id: "stale".into(),
            channel_type: "web".into(),
            version: "0.0.0".into(),
            features: Some(Features {
                max_message_bytes: 65_536,
                ..Default::default()
            }),
        })),
    })
    .await
    .unwrap();
    let mut req = tonic::Request::new(tokio_stream::wrappers::ReceiverStream::new(rx));
    req.metadata_mut().insert(
        kubeclaw_coordinator::channel::auth::CRED_HEADER,
        tonic::metadata::MetadataValue::try_from(credential).unwrap(),
    );
    let mut stream = client.session(req).await.unwrap().into_inner();
    let first = stream.message().await.unwrap().unwrap();
    assert!(
        matches!(first.payload, Some(coordinator_msg::Payload::Registered(_))),
        "{first:?}"
    );
    let counted = |text: &str| {
        text.lines()
            .find(|l| l.starts_with("kubeclaw_channel_oidc_override_refused_total{reason=\"install_issuer\",where=\"verify\"}"))
            .and_then(|l| l.rsplit(' ').next())
            .and_then(|n| n.parse::<u64>().ok())
            .unwrap_or(0)
    };
    let before = counted(&kubeclaw_coordinator::metrics::render_all());
    tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Inbound(Inbound {
            conversation_ref: "c".into(),
            native_identity: "n".into(),
            text: "hi".into(),
            idempotency_key: "k".into(),
            signed_payload: oidc_token_for(&private, ISSUER, "tenant").into_bytes(),
            ..Default::default()
        })),
    })
    .await
    .unwrap();
    let end = tokio::time::timeout(HANG, async {
        loop {
            let m = stream.message().await.unwrap().expect("stream open");
            if let Some(coordinator_msg::Payload::OutboundEnd(e)) = m.payload {
                return e;
            }
        }
    })
    .await
    .expect("a terminal frame");
    assert!(end.error.is_some(), "the verify is refused: {end:?}");
    assert!(
        counted(&kubeclaw_coordinator::metrics::render_all()) > before,
        "the refusal came from the override rules (the install issuer was reserved), not from a later failure"
    );
}

/// The gateway's `/v1/messages` route comes from the `anthropic` provider of the configured LLM routing (the wiring calls
/// `with_messages_route`): a prefixed provider gives its entry and path, and no provider gives the built-in `anthropic` and `/v1/messages`.
#[tokio::test]
async fn the_gateway_messages_route_comes_from_the_configured_anthropic_provider() {
    use kubeclaw_coordinator::llm::routing_config::LlmRouting;
    use kubeclaw_coordinator::llm::upstream::UpstreamRoute;
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let mut cfg = config();
    cfg.llm = LlmRouting::parse(
        Some(std::ffi::OsStr::new(
            "anthropic=anthropic:compat:/anthropic/v1/messages",
        )),
        None,
    )
    .unwrap();
    let mut catalog = Catalog::default();
    catalog.entries.push(host_entry("compat"));
    let w = wiring(pool, cfg, catalog, trusting()).await.unwrap();
    assert_eq!(
        w.gateway_state.messages_route(),
        &UpstreamRoute::new("compat", "/anthropic/v1/messages")
    );

    let (pool, _g2) = kubeclaw_test_support::fresh_db().await;
    let w = wiring(pool, config(), Catalog::default(), trusting())
        .await
        .unwrap();
    assert_eq!(
        w.gateway_state.messages_route(),
        &UpstreamRoute::new("anthropic", "/v1/messages")
    );
}

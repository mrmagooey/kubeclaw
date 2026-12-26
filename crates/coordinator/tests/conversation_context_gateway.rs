//! The gateway callee token carries `conversation_kind` when the callee declares it (docs/specs/2026-10-30-v2-conversation-context.md
//! 4.3): a user-mode (turn) delegation reads the stored kind of ITS conversation; a service-mode delegation (a capability acting as
//! itself, including a gap-6 `svc:<cap>` delegation) has no conversation and reads "group". Real gateway router, real Postgres.
mod common;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use kubeclaw_broker::{DelegationClaims, DelegationMode, KeyRing};
use kubeclaw_coordinator::gateway::{router, GatewayConfig, GatewayState};
use kubeclaw_coordinator::turn::live::LiveTurns;
use kubeclaw_coordinator::{CallResult, FakeCapability, McpTool};
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use uuid::Uuid;

const CHAN: &str = "chan";

fn ep(name: &str) -> String {
    format!("http://{name}:8080/mcp")
}

struct W {
    addr: std::net::SocketAddr,
    ring: KeyRing,
    fake: Arc<FakeCapability>,
    turn_token: String,
    service_token: String,
    _g: kubeclaw_test_support::Guard,
}

async fn world(stored_kind: Option<i16>) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    common::insert_channel(&pool, CHAN).await;
    let user = common::insert_user(&pool, "u").await.0;
    let svc: Uuid = sqlx::query_scalar(r#"INSERT INTO "user" (username, kind) VALUES ('svc:summarise', 'service') RETURNING id"#)
        .fetch_one(&pool)
        .await
        .unwrap();
    for (name, uses, claims) in [
        ("summarise", json!({"capabilities": ["echo"]}), Value::Null),
        ("echo", json!({}), json!({"conversation_kind": true})),
    ] {
        sqlx::query("INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, uses, identity_claims) VALUES ($1, $2, $3, '{}', '{}', $4, $5)")
            .bind(name)
            .bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64)))
            .bind(ep(name))
            .bind(&uses)
            .bind(if claims.is_null() { None } else { Some(claims) })
            .execute(&pool)
            .await
            .unwrap();
    }
    sqlx::query("INSERT INTO conversation (channel_instance_id, conversation_ref, kind) VALUES ($1, 'conv', $2)")
        .bind(CHAN)
        .bind(stored_kind)
        .execute(&pool)
        .await
        .unwrap();
    common::grant_both(&pool, &PrincipalId(user), CHAN, "capability:echo").await;
    common::grant_role(&pool, "user", &svc.to_string(), "invoke", "capability:echo").await;
    let fake = Arc::new(FakeCapability::new(
        vec![McpTool { name: "echo".into(), description: "d".into(), input_schema: json!({"type": "object"}), title: None, output_schema: None, annotations: None }],
        HashMap::from([("echo".to_string(), CallResult { content: json!([{"type": "text", "text": "echoed"}]), is_error: false, structured_content: None })]),
    ));
    let ring = KeyRing::generate("k1");
    let live = Arc::new(LiveTurns::default());
    let state = GatewayState::try_new(
        pool.clone(),
        Arc::new(SqlPolicyEngine::new(pool.clone())),
        Some(ring.clone()),
        live.clone(),
        GatewayConfig::from_lookup(|_| None).unwrap(),
        "http://127.0.0.1:1",
    )
    .unwrap()
    .with_capabilities(fake.clone());
    state.set_output_rules(kubeclaw_coordinator::output_rules::OutputRules::empty());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(Arc::new(state));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    std::mem::forget(live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap()); // the turn is live for the whole test
    let mint = |c: &DelegationClaims| {
        let mut c = c.clone();
        common::bind_call(&live, &mut c);
        ring.mint_delegation(&c, Duration::from_secs(120)).unwrap()
    };
    let turn_token = mint(&DelegationClaims { tree: None, cid: Some(DelegationClaims::test_turn_cid()),
        agent_run: None,
        guard_hops: None,
        sub: user.to_string(),
        via: "capability:summarise".into(),
        mode: DelegationMode::Turn,
        turn_id: Some("t1".into()),
        channel_instance: Some(CHAN.into()),
        conversation_ref: Some("conv".into()),
        depth: 1,
        epoch: None,
        task_id: None,
        scope: kubeclaw_broker::ScopeClaim::Unscoped,
    });
    let service_token = mint(&DelegationClaims { tree: None, cid: None,
        agent_run: None,
        guard_hops: None,
        sub: svc.to_string(),
        via: "capability:summarise".into(),
        mode: DelegationMode::Service,
        turn_id: None,
        channel_instance: None,
        conversation_ref: None,
        depth: 1,
        epoch: Some(0),
        task_id: None,
        scope: kubeclaw_broker::ScopeClaim::Unscoped,
    });
    W { addr, ring, fake, turn_token, service_token, _g: g }
}

async fn call_echo(w: &W, token: &str) {
    let resp = reqwest::Client::new()
        .post(format!("http://{}/mcp", w.addr))
        .header("x-kubeclaw-delegation", token)
        .json(&json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": "echo__echo", "arguments": {}}}))
        .send()
        .await
        .unwrap();
    let v: Value = resp.json().await.unwrap();
    assert_ne!(v["result"]["isError"], json!(true), "{v}");
}

/// The identity token the callee `echo` received for its `echo` tool.
fn callee_claims(w: &W) -> kubeclaw_broker::IdentityClaims {
    let (_, token, _) = w.fake.calls().into_iter().find(|(e, _, t)| e == &ep("echo") && t == "echo").expect("the callee was dialled");
    w.ring.verifying_only().verify_identity(&token, "echo").expect("verifies for aud=echo")
}

#[tokio::test]
async fn a_user_mode_callee_reads_the_stored_kind_of_the_delegations_conversation() {
    for (stored, want) in [(Some(1i16), "direct"), (Some(2), "group"), (None, "group")] {
        let w = world(stored).await;
        call_echo(&w, &w.turn_token).await;
        let c = callee_claims(&w);
        assert_eq!(c.conversation_kind.as_deref(), Some(want), "stored {stored:?}");
        assert_eq!(c.conversation_ref, "conv");
    }
}

#[tokio::test]
async fn a_service_mode_callee_reads_group_even_when_a_direct_conversation_exists() {
    let w = world(Some(1)).await;
    call_echo(&w, &w.service_token).await;
    let c = callee_claims(&w);
    assert_eq!(c.conversation_kind.as_deref(), Some("group"), "service mode has no conversation (D4)");
    assert_eq!(c.channel_verified, None, "and no channel");
    // positive control: the same callee under the user-mode delegation reads direct
    call_echo(&w, &w.turn_token).await;
    let last = w.fake.calls().into_iter().filter(|(e, _, t)| e == &ep("echo") && t == "echo").last().unwrap();
    assert_eq!(w.ring.verifying_only().verify_identity(&last.1, "echo").unwrap().conversation_kind.as_deref(), Some("direct"));
}

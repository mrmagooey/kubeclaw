//! Cross-replica forwarding with REAL `kubeclaw-coordinator` binaries on one database and one shared keyring (HA R10, Task 8).
//!
//! The model is a gated stub Anthropic server in this process: every request of a turn is held until released, while a gateway call
//! of a test (its body carries [`MARKER`]) is answered at once and counted apart. Replica A runs a real inbound turn held INSIDE a call
//! of the capability `rag` that parks, so it owns a live turn at execution 0 with a call in flight; a delegation of that call is what a
//! test presents to the gateway (the one the capability received, re-signed with the shared keyring when a test changes its `via`).
//!
//! Nothing here sleeps for synchronisation: every wait is an `until` on a table, a route or a metric with a deadline. Freezes are
//! SIGSTOP/SIGCONT, death is SIGKILL, and a lapsed lease is a SQL backdate. The only fixed windows are "nothing further happens" checks.

mod common;

use common::approvals_world::{seed_password, PASSWORD};
use common::binary::Coordinator;
use common::llm_stub::LlmStub;
use common::mcp_stub::McpStub;
use common::process::{
    connect, count, facts, gateway_post, insert_instance_and_user, replica_id, send_inbound, until,
    Adapter, GatewayReply, START,
};
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const CHAN: &str = "chan-f";
const CONV: &str = "conv-1";
const MARKER: &str = "GWCALL-MARKER";
const MODEL: &str = "stub-model";

const MSG_OK: &str = "kubeclaw_gateway_requests_total{route=\"messages\",outcome=\"ok\"}";
const MSG_FORWARDED: &str =
    "kubeclaw_gateway_requests_total{route=\"messages\",outcome=\"forwarded\"}";
const FWD_OK: &str = "kubeclaw_gateway_forwarded_total{result=\"ok\"}";
const FWD_RETRIED: &str = "kubeclaw_gateway_forwarded_total{result=\"retried_ok\"}";
const FWD_NO_OWNER: &str = "kubeclaw_gateway_forwarded_total{result=\"no_owner\"}";
const FWD_UNREACHABLE: &str = "kubeclaw_gateway_forwarded_total{result=\"unreachable\"}";
const FWD_CHANGED: &str = "kubeclaw_gateway_forwarded_total{result=\"owner_changed\"}";
const NOT_LIVE: &str = "kubeclaw_gateway_not_owner_total{reason=\"not_live\"}";
const NOT_FENCED: &str = "kubeclaw_gateway_not_owner_total{reason=\"fenced\"}";
const FENCED: &str = "kubeclaw_turns_total{kind=\"inbound\",outcome=\"fenced\"}";
const ADMIN_FWD_OK: &str = "kubeclaw_admin_forwarded_total{result=\"ok\"}";

/// One database, one keyring, one model stub, one channel user; replicas are started one by one with [`Rig::launch`].
struct Rig {
    url: String,
    pool: PgPool,
    stub: LlmStub,
    ring: String,
    user: Uuid,
    /// The capability `rag`: a turn of [`Rig::new`] is held in its parked `lookup` call.
    callee: McpStub,
    /// The turn is held in a call (not in the model or an approval).
    in_call: bool,
    reps: Vec<Coordinator>,
    ids: Vec<Uuid>,
    adapter: Option<Adapter>,
    _g: kubeclaw_test_support::Guard,
}

impl Drop for Rig {
    /// A failing test prints every replica's log: every wait is a deadline panic, so this is where a timeout shows its cause.
    fn drop(&mut self) {
        if std::thread::panicking() {
            for (i, r) in self.reps.iter().enumerate() {
                eprintln!("---- replica {i} log ----\n{}", r.log());
            }
        }
    }
}

impl Rig {
    async fn new() -> Rig {
        let stub = LlmStub::gated_except_calling(MARKER, "rag__lookup", json!({"q": 1}), 2).await;
        Self::build(stub, true).await
    }

    async fn with_stub(stub: LlmStub) -> Rig {
        Self::build(stub, false).await
    }

    async fn build(stub: LlmStub, in_call: bool) -> Rig {
        use kubeclaw_test_support::fixtures::grant_role;
        let (url, g) = kubeclaw_test_support::fresh_db_url().await;
        let pool = PgPool::connect(&url).await.unwrap();
        let user = insert_instance_and_user(&pool, CHAN).await;
        let callee = McpStub::start().await;
        sqlx::query("INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, uses) VALUES ('rag', $1, $2, '{}', '{}', '{\"llm\": true}'::jsonb)")
            .bind(format!("registry.example/rag@sha256:{}", "0".repeat(64)))
            .bind(callee.endpoint())
            .execute(&pool)
            .await
            .unwrap();
        grant_role(&pool, "user", &user.to_string(), "llm:messages").await;
        grant_role(&pool, "channel_instance", CHAN, "llm:messages").await;
        // `summarise` may call `rag` (the `/mcp` tests); the seeded channel is unverified, so its ceiling must allow every call too.
        sqlx::query("INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, uses) VALUES ('summarise', $1, 'http://summarise:8080/mcp', '{}', '{}', '{\"capabilities\": [\"rag\"]}'::jsonb)")
            .bind(format!("registry.example/summarise@sha256:{}", "0".repeat(64)))
            .execute(&pool)
            .await
            .unwrap();
        grant_role(&pool, "user", &user.to_string(), "capability:rag").await;
        grant_role(&pool, "channel_instance", CHAN, "capability:rag").await;
        for resource in ["llm:messages", "capability:rag"] {
            sqlx::query("INSERT INTO role_permission (role_id, verb, resource) SELECT id, 'invoke', $1 FROM role WHERE name = 'unverified-ceiling'")
                .bind(resource)
                .execute(&pool)
                .await
                .unwrap();
        }
        Rig {
            url,
            pool,
            stub,
            ring: kubeclaw_broker::KeyRing::generate("k1").to_json().unwrap(),
            user,
            callee,
            in_call,
            reps: Vec::new(),
            ids: Vec::new(),
            adapter: None,
            _g: g,
        }
    }

    fn env(&self, extra: &[(&str, &str)]) -> Vec<(String, String)> {
        let mut e = vec![
            (
                "KUBECLAW_BROKER_ANTHROPIC_BASE_URL".to_string(),
                self.stub.base_url(),
            ),
            ("KUBECLAW_COORDINATOR_SIGNAL_POLL_MS".into(), "500".into()),
            ("KUBECLAW_GATEWAY_ALLOWED_MODELS".into(), MODEL.into()),
        ];
        e.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        e
    }

    /// Starts a ready replica (`extra` is applied last); returns its index. `active` false starts a single-mode coordinator.
    async fn launch_as(&mut self, active: bool, extra: &[(&str, &str)]) -> usize {
        let env = self.env(extra);
        let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let mut c = if active {
            Coordinator::launch_active_sharing(&self.url, &env, &self.ring)
        } else {
            Coordinator::launch_sharing(&self.url, &env, &self.ring)
        };
        c.wait_ready(START);
        let id = replica_id(&self.pool, &c.grpc).await;
        until("the replica is ready", || async {
            sqlx::query_scalar::<_, bool>(
                "SELECT ready_since IS NOT NULL FROM coordinator_instance WHERE id = $1",
            )
            .bind(id)
            .fetch_one(&self.pool)
            .await
            .unwrap()
            .then_some(())
        })
        .await;
        self.reps.push(c);
        self.ids.push(id);
        self.reps.len() - 1
    }

    async fn launch(&mut self) -> usize {
        self.launch_as(true, &[]).await
    }

    /// A real inbound turn on replica `at`, held in the model; `(turn id, execution)` once the row is `running` there.
    async fn hold_turn_on(&mut self, at: usize) -> (String, i32) {
        let adapter = connect(&self.reps[at].grpc, CHAN).await;
        send_inbound(&adapter, CONV, "k-1").await;
        self.adapter = Some(adapter);
        self.stub.wait_calls(1).await;
        if self.in_call {
            until("the turn's call is parked in the capability", || async {
                (self.callee.dialled() >= 1).then_some(())
            })
            .await;
        }
        let owner = self.ids[at];
        let (id, f) = until("the running turn row", || async { facts(&self.pool).await }).await;
        assert_eq!((f.0.as_str(), f.2), ("running", owner), "{f:?}");
        (id.to_string(), f.3)
    }

    async fn token(&self, turn: &str, epoch: i32) -> String {
        self.token_via("capability:rag", turn, epoch).await
    }

    /// A delegation of the turn's call in flight at `epoch` (waits for the replica running that execution to dial the capability),
    /// presented as `via`.
    async fn token_via(&self, via: &str, turn: &str, epoch: i32) -> String {
        let ring = kubeclaw_broker::KeyRing::from_json(&self.ring).unwrap();
        let mut claims = until(
            "a call of the turn at that execution is in flight",
            || async {
                self.callee.delegations().iter().rev().find_map(|d| {
                    let c = ring.verify_delegation(d).ok()?;
                    (c.turn_id.as_deref() == Some(turn) && c.epoch.unwrap_or(0) == epoch)
                        .then_some(c)
                })
            },
        )
        .await;
        claims.via = via.to_string();
        ring.mint_delegation(&claims, std::time::Duration::from_secs(300))
            .unwrap()
    }

    /// The owner row of the turn: `(owner, execution)`.
    async fn owner_of(&self, turn: &str) -> (Uuid, i32) {
        sqlx::query_as("SELECT owner_instance, execution FROM turn WHERE id = $1::uuid")
            .bind(turn)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    /// A `POST /v1/messages` of a test through replica `via`.
    async fn message(&self, via: usize, token: &str) -> GatewayReply {
        let body = json!({"model": MODEL, "max_tokens": 10, "messages": [{"role": "user", "content": MARKER}]});
        gateway_post(&self.reps[via].gateway, "/v1/messages", token, &body, &[]).await
    }

    fn n(&self, at: usize, series: &str) -> f64 {
        count(&self.reps[at], series)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_gateway_call_sent_to_the_non_owner_is_served_by_the_owner() {
    let _s = SERIAL.lock().await;
    let mut r = Rig::new().await;
    let a = r.launch().await;
    let b = r.launch().await;
    let (turn, epoch) = r.hold_turn_on(a).await;
    let token = r.token(&turn, epoch).await;
    let (a_ok, b_fwd) = (r.n(a, MSG_OK), r.n(b, FWD_OK));

    let reply = r.message(b, &token).await;
    assert_eq!(reply.status, 200, "{}", reply.text);
    until("A counts the served call", || async {
        (r.n(a, MSG_OK) == a_ok + 1.0).then_some(())
    })
    .await;
    assert_eq!(r.n(b, FWD_OK), b_fwd + 1.0, "B forwarded it once");
    // B's own request counter counts the hop as `forwarded`, never as `ok`: the served call is counted once, by A.
    assert_eq!(r.n(b, MSG_FORWARDED), 1.0, "B counted the hop");
    assert_eq!(r.n(b, MSG_OK), 0.0, "B did not count it as served");
    assert_eq!(r.stub.marked_calls(), 1, "one upstream request");
}

/// The turn's lease lapses by SQL (this replaces waiting 60 s for it).
async fn lapse_lease(pool: &PgPool, turn: &str) {
    sqlx::query("UPDATE turn SET lease_until = now() - interval '1 second' WHERE id = $1::uuid")
        .bind(turn)
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_thawed_ex_owner_refuses_a_call_through_a_stale_cache_entry_and_the_new_owner_serves_it()
{
    let _s = SERIAL.lock().await;
    let mut r = Rig::new().await;
    let a = r.launch().await;
    // C never claims by its own recovery tick (60 s), so the replica that takes the turn over is the one started after the freeze.
    let c = r
        .launch_as(true, &[("KUBECLAW_UNSTABLE_RECOVERY_TICK_MS", "60000")])
        .await;
    let (turn, e0) = r.hold_turn_on(a).await;
    assert_eq!(e0, 0);

    // C forwards one call to A and so caches A as the owner of the turn.
    let reply = r.message(c, &r.token(&turn, 0).await).await;
    assert_eq!(reply.status, 200, "{}", reply.text);
    assert_eq!(r.n(c, FWD_OK), 1.0);
    assert_eq!(r.stub.marked_calls(), 1);

    // A freezes, its lease lapses, B starts and its startup pass takes the turn over at the next execution.
    r.reps[a].sigstop();
    lapse_lease(&r.pool, &turn).await;
    let b = r.launch().await;
    until("B owns the turn at execution 1", || async {
        (r.owner_of(&turn).await == (r.ids[b], 1)).then_some(())
    })
    .await;
    r.reps[a].sigcont();

    // The call carries B's execution. C's cached entry still names A: A answers 421 before applying anything and C looks up again.
    let reply = r.message(c, &r.token(&turn, 1).await).await;
    assert_eq!(reply.status, 200, "{}", reply.text);
    assert_eq!(r.n(c, FWD_RETRIED), 1.0, "served after one 421");
    assert_eq!(r.n(c, FWD_CHANGED), 0.0);
    assert_eq!(
        r.n(a, NOT_LIVE) + r.n(a, NOT_FENCED),
        1.0,
        "A refused exactly once"
    );
    assert_eq!(
        r.stub.marked_calls(),
        2,
        "one upstream request for the second call: the refusal applied nothing"
    );
    // B served it (its own counter), and A's counter did not move for it.
    until("B counts the served call", || async {
        (r.n(b, MSG_OK) == 1.0).then_some(())
    })
    .await;
    assert_eq!(r.n(a, MSG_OK), 1.0, "A served only the first call");
    // The thawed A stops its stale execution: its lease loop (or the refusal) fences it.
    until("A counts the execution as fenced", || async {
        (r.n(a, FENCED) == 1.0).then_some(())
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_call_to_a_replica_killed_with_kill9_answers_503_until_the_row_ages_out_then_turn_ended_or_the_new_owner(
) {
    let _s = SERIAL.lock().await;
    let mut r = Rig::new().await;
    let a = r.launch().await;
    let c = r
        .launch_as(true, &[("KUBECLAW_UNSTABLE_RECOVERY_TICK_MS", "60000")])
        .await;
    let (turn, _) = r.hold_turn_on(a).await;
    r.reps[a].kill9();

    // A's row still reads alive (its heartbeat has not aged): C dials it, is refused twice and answers 503, not turn_ended.
    let reply = r.message(c, &r.token(&turn, 0).await).await;
    assert_eq!(reply.status, 503, "{}", reply.text);
    assert!(reply.text.contains("owner_unavailable"), "{}", reply.text);
    assert_eq!(r.n(c, FWD_UNREACHABLE), 1.0);
    assert_eq!(r.stub.marked_calls(), 0, "nothing reached the model");

    // B starts; its startup pass finds the dead owner's lock free and takes the turn over at execution 1.
    let b = r.launch().await;
    until("B owns the turn at execution 1", || async {
        (r.owner_of(&turn).await == (r.ids[b], 1)).then_some(())
    })
    .await;
    let reply = r.message(c, &r.token(&turn, 1).await).await;
    assert_eq!(reply.status, 200, "{}\n", reply.text);
    assert_eq!(r.stub.marked_calls(), 1, "the new owner served it");
    assert_eq!(r.n(c, FWD_NO_OWNER), 0.0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_call_after_the_killed_owners_row_aged_out_with_no_takeover_answers_turn_ended() {
    let _s = SERIAL.lock().await;
    let mut r = Rig::new().await;
    let a = r.launch().await;
    let c = r
        .launch_as(true, &[("KUBECLAW_UNSTABLE_RECOVERY_TICK_MS", "60000")])
        .await;
    let (turn, _) = r.hold_turn_on(a).await;
    r.reps[a].kill9();
    // The dead replica sends no more heartbeats: its row ages out (backdated here instead of waiting 15 s).
    sqlx::query(
        "UPDATE coordinator_instance SET last_seen_at = now() - interval '1 minute' WHERE id = $1",
    )
    .bind(r.ids[a])
    .execute(&r.pool)
    .await
    .unwrap();
    let reply = r.message(c, &r.token(&turn, 0).await).await;
    assert_eq!(
        (reply.status, reply.code().as_str()),
        (401, "turn_ended"),
        "{}",
        reply.text
    );
    assert_eq!(r.n(c, FWD_NO_OWNER), 1.0);
    assert_eq!(r.n(c, FWD_UNREACHABLE), 0.0, "no connect was tried");
    assert_eq!(r.stub.marked_calls(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_turn_scope_cancel_through_the_non_owner_cancels_the_owners_call() {
    let _s = SERIAL.lock().await;
    let mut r = Rig::new().await;
    let a = r.launch().await;
    let b = r.launch().await;
    let (turn, epoch) = r.hold_turn_on(a).await;
    let token = r.token_via("capability:summarise", &turn, epoch).await;
    let call = json!({"jsonrpc": "2.0", "id": 41, "method": "tools/call", "params": {"name": "rag__lookup", "arguments": {"q": 1}}});

    // The call goes to B, is forwarded to A, and parks in the capability.
    let b_gateway = r.reps[b].gateway.clone();
    let call_token = token.clone();
    let in_flight =
        tokio::spawn(
            async move { gateway_post(&b_gateway, "/mcp", &call_token, &call, &[]).await },
        );
    // The turn's own parked call is the first dial; the test's call is the second.
    until("A dials the capability", || async {
        (r.callee.dialled() == 2).then_some(())
    })
    .await;
    // The cancel is posted to B too: the forward step carries it to A, which holds the call.
    let cancel =
        json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 41}});
    let reply = gateway_post(&r.reps[b].gateway, "/mcp", &token, &cancel, &[]).await;
    assert_eq!(reply.status, 202, "{}", reply.text);
    let reply = in_flight.await.unwrap();
    assert_eq!(reply.status, 200, "{}", reply.text);
    let v: Value = serde_json::from_str(&reply.text).unwrap();
    assert_eq!(v["result"]["isError"], json!(true), "{v}");
    assert_eq!(
        v["result"]["content"][0]["text"],
        json!("the caller cancelled the call"),
        "{v}"
    );
    until("the capability saw its call dropped", || async {
        r.callee.dropped().then_some(())
    })
    .await;
    assert_eq!(
        r.callee.dialled(),
        2,
        "only A dialled: the turn's call and the test's"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn activity_detail_through_the_non_owner_is_served_by_the_owner() {
    let _s = SERIAL.lock().await;
    let mut r = Rig::new().await;
    seed_password(&r.pool, kubeclaw_store::PrincipalId(r.user)).await;
    let username: String = sqlx::query_scalar(r#"SELECT username FROM "user" WHERE id = $1"#)
        .bind(r.user)
        .fetch_one(&r.pool)
        .await
        .unwrap();
    let a = r.launch().await;
    let b = r.launch().await;
    let (turn, _) = r.hold_turn_on(a).await;
    let sock = |c: &Coordinator| -> std::net::SocketAddr { c.admin.parse().unwrap() };
    let token_a = common::http_login(sock(&r.reps[a]), &username, PASSWORD).await;
    let token_b = common::http_login(sock(&r.reps[b]), &username, PASSWORD).await;
    let get = |admin: String, token: String| {
        let path = format!("/v1/activity/turns/{turn}");
        async move {
            let resp = reqwest::Client::new()
                .get(format!("http://{admin}{path}"))
                .bearer_auth(token)
                .send()
                .await
                .unwrap();
            (
                resp.status().as_u16(),
                resp.json::<Value>().await.unwrap_or(Value::Null),
            )
        }
    };
    let (status, via_a) = get(r.reps[a].admin.clone(), token_a).await;
    assert_eq!(status, 200, "{via_a}");
    let before = r.n(b, ADMIN_FWD_OK);
    let (status, via_b) = get(r.reps[b].admin.clone(), token_b).await;
    assert_eq!(status, 200, "{via_b}");
    assert_eq!(r.n(b, ADMIN_FWD_OK), before + 1.0, "B forwarded the read");
    // The owner's view: A's hub (its epoch), the same turn, not a copy B made.
    assert_eq!(via_b["epoch"], via_a["epoch"], "{via_a}\n{via_b}");
    assert_eq!(via_b["turn"]["id"], json!(turn), "{via_b}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_peer_check_reports_reachable_for_two_real_replicas() {
    let _s = SERIAL.lock().await;
    let mut r = Rig::new().await;
    let a = r.launch().await;
    let b = r.launch().await;
    // The first pass runs 5 s after readiness; the test waits for it (the loop's period is not shortened).
    for at in [a, b] {
        for port in ["gateway", "admin"] {
            let series = format!("kubeclaw_peer_reachable{{port=\"{port}\"}}");
            until("the peer check reports the port reachable", || async {
                (r.reps[at].metric(&series) == Some(1.0)).then_some(())
            })
            .await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn single_mode_process_serves_a_turn_call_with_no_forward_series_movement() {
    let _s = SERIAL.lock().await;
    let mut r = Rig::new().await;
    let s = r.launch_as(false, &[]).await;
    let (turn, epoch) = r.hold_turn_on(s).await;
    let reply = r.message(s, &r.token(&turn, epoch).await).await;
    assert_eq!(reply.status, 200, "{}", reply.text);
    assert_eq!(r.n(s, MSG_OK), 1.0);
    assert_eq!(r.stub.marked_calls(), 1);
    for series in [
        FWD_OK,
        FWD_RETRIED,
        FWD_CHANGED,
        FWD_NO_OWNER,
        FWD_UNREACHABLE,
        NOT_LIVE,
        NOT_FENCED,
        ADMIN_FWD_OK,
    ] {
        assert_eq!(r.n(s, series), 0.0, "{series} moved in single mode");
    }
    assert!(
        r.reps[s]
            .metric("kubeclaw_peer_reachable{port=\"gateway\"}")
            .is_none(),
        "no peer series in single mode"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_delegate_through_the_non_owner_sees_can_decide_for_a_live_approval() {
    use common::delegated_http as dh;
    use kubeclaw_store::access_grant::Scope;
    use kubeclaw_test_support::fixtures::grant_role;
    let _s = SERIAL.lock().await;
    // The model answers its first request with a call of the approval-gated `mail__send`: a real gate on A raises the approval.
    let mut r =
        Rig::with_stub(LlmStub::calling("mail__send", json!({"to": "carol@example.com"})).await)
            .await;
    let mail = McpStub::start().await;
    sqlx::query("INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, approval_tools) VALUES ('mail', $1, $2, '{}', '{}', '[\"send\"]'::jsonb)")
        .bind(format!("registry.example/mail@sha256:{}", "0".repeat(64)))
        .bind(mail.endpoint())
        .execute(&r.pool)
        .await
        .unwrap();
    grant_role(&r.pool, "user", &r.user.to_string(), "capability:mail").await;
    grant_role(&r.pool, "channel_instance", CHAN, "capability:mail").await;
    sqlx::query("INSERT INTO role_permission (role_id, verb, resource) SELECT id, 'invoke', 'capability:mail' FROM role WHERE name = 'unverified-ceiling'")
        .execute(&r.pool)
        .await
        .unwrap();
    // bob may decide the user's approvals and invoke the gated tool.
    let bob = common::insert_user(&r.pool, "bob").await;
    seed_password(&r.pool, bob).await;
    let owner_name: String = sqlx::query_scalar(r#"SELECT username FROM "user" WHERE id = $1"#)
        .bind(r.user)
        .fetch_one(&r.pool)
        .await
        .unwrap();
    dh::grant(
        &r.pool,
        "bob",
        &owner_name,
        &[Scope::ApprovalsDecide],
        &owner_name,
    )
    .await;
    grant_role(&r.pool, "user", &bob.0.to_string(), "capability:mail").await;

    let a = r.launch().await;
    let b = r.launch().await;
    let (_turn, _) = r.hold_turn_on(a).await;
    let id: Uuid = until("the gate's pending approval row", || async {
        sqlx::query_scalar("SELECT id FROM approval_request WHERE state = 'pending'")
            .fetch_optional(&r.pool)
            .await
            .unwrap()
    })
    .await;
    let token_b = common::http_login(r.reps[b].admin.parse().unwrap(), "bob", PASSWORD).await;
    let path = format!("/v1/delegated/approvals/{id}");
    // The entry is published to the API a moment after the row exists: wait for the arguments from the owner.
    let one: Value = until("B shows the live arguments of A's approval", || async {
        let (status, v) = dh::get(r.reps[b].admin.parse().unwrap(), &token_b, &path).await;
        (status == 200 && v["can_decide"] == json!(true)).then_some(v)
    })
    .await;
    assert_eq!(one["arguments"]["to"], json!("carol@example.com"), "{one}");
    assert!(one["arguments_sha256"].is_string(), "{one}");
    assert_eq!(mail.dialled(), 0, "the gated tool has not run");
}

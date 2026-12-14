//! Approvals across REAL `kubeclaw-coordinator` binaries on one database (HA R8, Task 7): a pending approval row of a turn on replica A is
//! decided through replica B (the API and `/approve CODE`), the SSE stream on B shows the events, and the row's one winner, one audit row
//! and one event per transition hold against a racing second decider, a killed owner and a frozen owner.
//!
//! Feasibility (plan step 1): a REAL gated tool call needs the model stub to answer with a scripted `tool_use` of an approval-gated
//! capability tool, plus a seeded capability, its upstream stub and an approval policy on the profile, which is well past the 80-line
//! limit, so the rows are hand-seeded (`seed_pending_approval`): the decision and the stream do not need a gate. The turn on A is real
//! where an owner matters (it is held in the model stub); the waiter-wake path of a real gate is covered by `approval_waits.rs`'s two
//! control planes and the e2e tests. Every wait polls with a deadline; the only fixed windows are the "nothing else arrives" checks.

mod common;

use std::time::Duration;

use common::approvals_world::{seed_password, PASSWORD};
use common::binary::Coordinator;
use common::delegated_http::{Frame, Next, Sse};
use common::http_login;
use common::llm_stub::LlmStub;
use common::process::{
    connect, insert_instance_and_user, replica_id, seed_pending_approval, send_inbound, send_text,
    until, Adapter, SEEDED_CHAN, SEEDED_CONV, SEEDED_DIGEST, START,
};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

const EVENTS: &str = "/v1/approval-events";
/// How long "no further frame" is watched for.
const QUIET: Duration = Duration::from_millis(1500);

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn active(url: &str, stub: &LlmStub) -> Coordinator {
    Coordinator::launch_active_with(
        url,
        &[
            ("KUBECLAW_BROKER_ANTHROPIC_BASE_URL", &stub.base_url()),
            ("KUBECLAW_COORDINATOR_SIGNAL_POLL_MS", "500"),
            ("KUBECLAW_COORDINATOR_LEADER_POLL_MS", "500"),
            ("KUBECLAW_UNSTABLE_RECOVERY_TICK_MS", "500"),
        ],
    )
}

/// Two ready replicas on one database, one channel user with a password logged in on both, one adapter session per replica.
struct Rig {
    pool: PgPool,
    stub: LlmStub,
    a: Coordinator,
    b: Coordinator,
    a_id: Uuid,
    user: Uuid,
    token_a: String,
    token_b: String,
    adapter_b: Adapter,
    adapter_a: Adapter,
    _g: kubeclaw_test_support::Guard,
}

impl Drop for Rig {
    /// A failing test prints both replicas' logs (every wait is a deadline panic, so this is where a timeout shows its cause).
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!(
                "---- replica logs ----\nA:\n{}\nB:\n{}",
                self.a.log(),
                self.b.log()
            );
        }
    }
}

fn sock(addr: &str) -> std::net::SocketAddr {
    addr.parse().unwrap()
}

async fn rig() -> Rig {
    let (url, g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = PgPool::connect(&url).await.unwrap();
    let stub = LlmStub::start().await;
    let user = insert_instance_and_user(&pool, SEEDED_CHAN).await;
    seed_password(&pool, PrincipalId(user)).await;
    let username: String = sqlx::query_scalar(r#"SELECT username FROM "user" WHERE id = $1"#)
        .bind(user)
        .fetch_one(&pool)
        .await
        .unwrap();
    let (mut a, mut b) = (active(&url, &stub), active(&url, &stub));
    a.wait_ready(START);
    b.wait_ready(START);
    let (a_id, b_id) = (
        replica_id(&pool, &a.grpc).await,
        replica_id(&pool, &b.grpc).await,
    );
    for id in [a_id, b_id] {
        until("the replica is ready", || async {
            sqlx::query_scalar::<_, bool>(
                "SELECT ready_since IS NOT NULL FROM coordinator_instance WHERE id = $1",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
            .then_some(())
        })
        .await;
    }
    let (token_a, token_b) = (
        http_login(sock(&a.admin), &username, PASSWORD).await,
        http_login(sock(&b.admin), &username, PASSWORD).await,
    );
    let (adapter_a, adapter_b) = (
        connect(&a.grpc, SEEDED_CHAN).await,
        connect(&b.grpc, SEEDED_CHAN).await,
    );
    Rig {
        pool,
        stub,
        a,
        b,
        a_id,
        user,
        token_a,
        token_b,
        adapter_a,
        adapter_b,
        _g: g,
    }
}

impl Rig {
    /// A real inbound turn on A, held in the model stub; its id once the row is `running` on A.
    async fn hold_turn_on_a(&self) -> Uuid {
        send_inbound(&self.adapter_a, SEEDED_CONV, "k-hold").await;
        self.stub.wait_calls(1).await;
        until("the running turn row on A", || async {
            sqlx::query_scalar::<_, Uuid>(
                "SELECT id FROM turn WHERE state = 'running' AND owner_instance = $1",
            )
            .bind(self.a_id)
            .fetch_optional(&self.pool)
            .await
            .unwrap()
        })
        .await
    }

    /// A pending approval of the user for `turn` (a bare id when it is no turn).
    async fn seed(&self, turn: Uuid, code: &str) -> Uuid {
        seed_pending_approval(&self.pool, turn, self.a_id, self.user, code).await
    }

    async fn sse(&self, replica_b: bool, last: Option<&str>) -> Sse {
        let (addr, token) = if replica_b {
            (sock(&self.b.admin), &self.token_b)
        } else {
            (sock(&self.a.admin), &self.token_a)
        };
        Sse::open_from(addr, token, EVENTS, last)
            .await
            .unwrap_or_else(|e| panic!("the stream refused: {e:?}\n{}", self.logs()))
    }

    /// `POST /v1/approvals/:id/decision` through replica A or B.
    async fn decide(&self, replica_b: bool, id: Uuid, decision: &str) -> (u16, Value) {
        let (addr, token) = if replica_b {
            (&self.b.admin, &self.token_b)
        } else {
            (&self.a.admin, &self.token_a)
        };
        let resp = reqwest::Client::new()
            .post(format!("http://{addr}/v1/approvals/{id}/decision"))
            .bearer_auth(token)
            .json(&json!({"decision": decision, "arguments_sha256": SEEDED_DIGEST}))
            .send()
            .await
            .unwrap();
        (
            resp.status().as_u16(),
            resp.json().await.unwrap_or(Value::Null),
        )
    }

    fn logs(&self) -> String {
        format!("A:\n{}\nB:\n{}", self.a.log(), self.b.log())
    }

    async fn row(&self, id: Uuid) -> (String, Option<String>) {
        sqlx::query_as("SELECT state, resolution FROM approval_request WHERE id = $1")
            .bind(id)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    /// `(kind, state)` of every event of the approval, in id order.
    async fn events(&self, id: Uuid) -> Vec<(String, String)> {
        sqlx::query_as(
            "SELECT kind, payload->>'state' FROM approval_event WHERE approval_id = $1 ORDER BY id",
        )
        .bind(id)
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }

    async fn audits(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource LIKE 'approval:%'")
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
}

fn id_of(f: &Frame) -> i64 {
    f.id.as_deref()
        .unwrap_or_else(|| panic!("{} has no id", f.name))
        .parse()
        .unwrap_or_else(|_| panic!("{} id {:?} is not a decimal", f.name, f.id))
}

async fn quiet(sse: &mut Sse, what: &str) {
    assert!(
        matches!(sse.poll_next(QUIET).await, Next::Timeout),
        "{what}: a further frame arrived"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_decision_through_b_for_a_row_of_a_is_one_event_on_both_streams() {
    let _s = SERIAL.lock().await;
    let r = rig().await;
    let turn = r.hold_turn_on_a().await;
    let (mut sa, mut sb) = (r.sse(false, None).await, r.sse(true, None).await);
    assert_eq!(sa.next().await.name, "snapshot");
    assert_eq!(sb.next().await.name, "snapshot");

    let id = r.seed(turn, "ABCDEF").await;
    let (ca, cb) = (sa.next().await, sb.next().await);
    assert_eq!(
        (ca.name.as_str(), cb.name.as_str()),
        ("approval.created", "approval.created")
    );
    assert_eq!(id_of(&ca), id_of(&cb));
    assert_eq!(ca.data["id"], id.to_string());

    let (status, body) = r.decide(true, id, "approve").await;
    assert_eq!(
        (status, body["status"].as_str(), body["resolution"].as_str()),
        (200, Some("approved"), Some("api")),
        "{body}\n{}",
        r.logs()
    );
    let (ra, rb) = (sa.next().await, sb.next().await);
    assert_eq!(
        (ra.name.as_str(), rb.name.as_str()),
        ("approval.resolved", "approval.resolved")
    );
    assert_eq!(
        id_of(&ra),
        id_of(&rb),
        "the same decimal id on both streams"
    );
    assert!(id_of(&ra) > id_of(&ca));
    for f in [&ra, &rb] {
        assert_eq!(f.data["id"], id.to_string());
        assert_eq!(
            (f.data["status"].as_str(), f.data["resolution"].as_str()),
            (Some("approved"), Some("api"))
        );
    }
    quiet(&mut sa, "stream on A").await;
    quiet(&mut sb, "stream on B").await;
    assert_eq!(r.row(id).await, ("approved".into(), Some("api".into())));
    assert_eq!(
        r.events(id).await,
        vec![
            ("created".into(), "pending".into()),
            ("resolved".into(), "approved".into())
        ]
    );
    assert_eq!(r.audits().await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stream_resumes_on_b_after_a_is_kill9ed_with_no_gap() {
    let _s = SERIAL.lock().await;
    let mut r = rig().await;
    let mut sa = r.sse(false, None).await;
    assert_eq!(sa.next().await.name, "snapshot");
    let first = r.seed(Uuid::new_v4(), "ABCDEF").await;
    let second = r.seed(Uuid::new_v4(), "GHJKMN").await;
    sa.next().await;
    let last = id_of(&sa.next().await);
    drop(sa);

    r.a.kill9();
    // Committed while the client has no stream and A is dead: a decision through B and a new request.
    let (status, _) = r.decide(true, first, "deny").await;
    assert_eq!(status, 200, "{}", r.logs());
    let third = r.seed(Uuid::new_v4(), "PQRSTU").await;

    let mut sb = r.sse(true, Some(&last.to_string())).await;
    let (resolved, created) = (sb.next().await, sb.next().await);
    assert_eq!(
        (
            resolved.name.as_str(),
            id_of(&resolved),
            resolved.data["id"].as_str()
        ),
        (
            "approval.resolved",
            last + 1,
            Some(first.to_string().as_str())
        ),
        "no reset, no gap"
    );
    assert_eq!(
        (
            created.name.as_str(),
            id_of(&created),
            created.data["id"].as_str()
        ),
        (
            "approval.created",
            last + 2,
            Some(third.to_string().as_str())
        )
    );
    quiet(&mut sb, "resumed stream").await;
    assert_eq!(r.row(second).await.0, "pending");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn approve_code_on_b_decides_a_pending_row_owned_by_a() {
    let _s = SERIAL.lock().await;
    let r = rig().await;
    let turn = r.hold_turn_on_a().await;
    let id = r.seed(turn, "K7M2QX").await;

    send_text(&r.adapter_b, SEEDED_CONV, "k-approve-1", "/approve k7m2qx").await;
    let row = until("the row decided through B", || async {
        let row = r.row(id).await;
        (row.0 != "pending").then_some(row)
    })
    .await;
    assert_eq!(
        row,
        ("approved".into(), Some("channel".into())),
        "{}",
        r.logs()
    );
    until("the adapter's End of the command", || async {
        (r.adapter_b.ends.lock().unwrap().len() == 1).then_some(())
    })
    .await;
    assert!(r.adapter_b.end_errors.lock().unwrap().is_empty());
    assert_eq!(r.audits().await, 1);

    // The same code again: the failure text (code `no_pending_approval`), and nothing is written.
    send_text(&r.adapter_b, SEEDED_CONV, "k-approve-2", "/approve K7M2QX").await;
    until("the failure of the second attempt", || async {
        (*r.adapter_b.end_errors.lock().unwrap() == ["no_pending_approval"]).then_some(())
    })
    .await;
    assert_eq!(
        *r.adapter_b.end_error_messages.lock().unwrap(),
        ["No pending approval matches that code."],
        "the failure text is the one NO_PENDING_APPROVAL_MESSAGE"
    );
    assert_eq!(r.row(id).await, ("approved".into(), Some("channel".into())));
    assert_eq!(r.audits().await, 1);
    assert_eq!(
        r.events(id).await,
        vec![
            ("created".into(), "pending".into()),
            ("resolved".into(), "approved".into())
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_deciders_on_the_two_replicas_have_one_winner() {
    let _s = SERIAL.lock().await;
    let r = rig().await;
    let id = r.seed(Uuid::new_v4(), "ABCDEF").await;
    let ((sa, ba), (sb, bb)) = tokio::join!(
        r.decide(false, id, "approve"),
        r.decide(true, id, "approve")
    );
    let mut statuses = [sa, sb];
    statuses.sort_unstable();
    assert_eq!(statuses, [200, 409], "{ba} / {bb}\n{}", r.logs());
    let loser = if sa == 409 { &ba } else { &bb };
    assert!(loser.to_string().contains("not_pending"), "{loser}");
    assert_eq!(r.row(id).await, ("approved".into(), Some("api".into())));
    assert_eq!(r.audits().await, 1, "one audit row");
    assert_eq!(
        r.events(id).await,
        vec![
            ("created".into(), "pending".into()),
            ("resolved".into(), "approved".into())
        ],
        "one resolved event"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pending_row_of_a_kill9ed_owner_is_cancelled_by_the_peer_and_a_late_decision_is_refused()
{
    let _s = SERIAL.lock().await;
    let mut r = rig().await;
    let turn = r.hold_turn_on_a().await;
    let id = r.seed(turn, "ABCDEF").await;

    r.a.kill9();
    let row = until("B cancels the dead owner's pending row", || async {
        let row = r.row(id).await;
        (row.0 != "pending").then_some(row)
    })
    .await;
    assert_eq!(
        row,
        ("cancelled".into(), Some("coordinator_restart".into())),
        "{}",
        r.logs()
    );
    assert_eq!(
        r.events(id).await,
        vec![
            ("created".into(), "pending".into()),
            ("resolved".into(), "cancelled".into())
        ]
    );
    let (status, body) = r.decide(true, id, "approve").await;
    assert_eq!(status, 409, "{body}");
    assert!(body.to_string().contains("not_pending"), "{body}");
    assert_eq!(r.row(id).await.0, "cancelled");
    assert_eq!(r.audits().await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_frozen_owners_row_can_still_be_decided_on_the_peer() {
    let _s = SERIAL.lock().await;
    let r = rig().await;
    let turn = r.hold_turn_on_a().await;
    let id = r.seed(turn, "ABCDEF").await;

    r.a.sigstop();
    let (status, body) = r.decide(true, id, "approve").await;
    assert_eq!(status, 200, "{body}\n{}", r.logs());
    let snapshot = || async {
        sqlx::query_scalar::<_, String>(
            "SELECT to_jsonb(r)::text FROM approval_request r WHERE id = $1",
        )
        .bind(id)
        .fetch_one(&r.pool)
        .await
        .unwrap()
    };
    let (before, events) = (snapshot().await, r.events(id).await);
    assert_eq!(
        events,
        vec![
            ("created".into(), "pending".into()),
            ("resolved".into(), "approved".into())
        ]
    );

    r.a.sigcont();
    r.stub.release_first();
    until("the turn ends after the thaw", || async {
        sqlx::query_scalar::<_, bool>("SELECT state = 'ended' FROM turn WHERE id = $1")
            .bind(turn)
            .fetch_one(&r.pool)
            .await
            .unwrap()
            .then_some(())
    })
    .await;
    assert_eq!(snapshot().await, before, "no second write of the row");
    assert_eq!(r.events(id).await, events, "no duplicate event");
    assert_eq!(r.audits().await, 1);
}

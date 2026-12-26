//! The process tests of R11a (HA R11, Task 14): REAL `kubeclaw-coordinator` binaries on one database and one shared keyring, the model a
//! gated stub Anthropic server in this process (every model call of a turn is held until released; a gateway call of a test, whose body
//! carries [`MARKER`], is answered at once and counted apart).
//!
//! Covered: the drain of an active replica (readiness, the draining row, queued rows to the peer, the exit after the last running turn),
//! a drain cut at its window with the peer resuming the turn once, the listener-TLS refusal, single mode ignoring a drain value, a
//! forwarded call through a draining replica, and the connection budget of decision 15 (pool + 5 dedicated per replica) under load.
//!
//! Nothing sleeps for synchronisation: every wait is an `until` with a deadline on a table, a route, a metric or a log line. A turn is
//! held in the stub, a drain is kept open by that held turn, and nothing races on timing.

mod common;

use std::collections::BTreeMap;
use std::time::Duration;

use common::approvals_world::{seed_password, PASSWORD};
use common::binary::{http_get, Coordinator};
use common::delegated_http::Sse;
use common::llm_stub::LlmStub;
use common::mcp_stub::McpStub;
use common::process::{
    connect, count, gateway_post, insert_instance_and_user, replica_id, send_inbound, until,
    Adapter, GatewayReply, START,
};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const MARKER: &str = "ACTIVE-MODE-GWCALL";
const MODEL: &str = "stub-model";

const MSG_OK: &str = "kubeclaw_gateway_requests_total{route=\"messages\",outcome=\"ok\"}";
const FWD_OK: &str = "kubeclaw_gateway_forwarded_total{result=\"ok\"}";
const POOL_IN_USE: &str = "kubeclaw_db_pool_in_use_connections";
/// The INFO line of `config::parse_drain` in single mode.
const SINGLE_DRAIN_LINE: &str = "KUBECLAW_COORDINATOR_DRAIN_SECONDS is ignored in single mode";
/// The drain's own last line (`server::drain::run`).
const DRAIN_FINISHED: &str = "drain finished";

/// The channel instance of index `i` (each has its own user, `alice-native` on that instance).
fn chan(i: usize) -> String {
    format!("chan-{i}")
}

/// One turn row looked up by its conversation.
#[derive(Debug, Clone, PartialEq)]
struct TurnFacts {
    id: Uuid,
    state: String,
    end_reason: Option<String>,
    owner: Uuid,
    execution: i32,
    resume_count: i32,
}

/// One database, one keyring, one model stub, `channels` channel users; replicas are started one by one with [`Rig::launch`].
struct Rig {
    url: String,
    pool: PgPool,
    stub: LlmStub,
    ring: String,
    users: Vec<Uuid>,
    /// The capability `rag` of a rig whose turns are held INSIDE a parked call ([`Rig::new_in_call`]); its calls carry the delegations
    /// the gateway tests present.
    callee: Option<McpStub>,
    reps: Vec<Coordinator>,
    ids: Vec<Uuid>,
    adapters: Vec<Adapter>,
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
    async fn new(channels: usize) -> Rig {
        Self::with_stub(channels, LlmStub::gated_except(MARKER).await).await
    }

    /// A rig whose every turn is held in a call of `rag` that parks (its first model request answers with that call), so a turn has a
    /// call in flight whose delegation a test can present.
    async fn new_in_call(channels: usize) -> Rig {
        let stub =
            LlmStub::gated_except_calling(MARKER, "rag__lookup", json!({"q": 1}), usize::MAX).await;
        Self::build(channels, stub, true).await
    }

    async fn with_stub(channels: usize, stub: LlmStub) -> Rig {
        Self::build(channels, stub, false).await
    }

    async fn build(channels: usize, stub: LlmStub, in_call: bool) -> Rig {
        let callee = if in_call {
            Some(McpStub::start().await)
        } else {
            None
        };
        let endpoint = callee
            .as_ref()
            .map_or_else(|| "http://rag:8080/mcp".to_string(), McpStub::endpoint);
        let (url, g) = kubeclaw_test_support::fresh_db_url().await;
        let pool = PgPool::connect(&url).await.unwrap();
        sqlx::query("INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, uses) VALUES ('rag', $1, $2, '{}', '{}', '{\"llm\": true}'::jsonb)")
            .bind(format!("registry.example/rag@sha256:{}", "0".repeat(64)))
            .bind(endpoint)
            .execute(&pool)
            .await
            .unwrap();
        for resource in ["llm:messages", "capability:rag"] {
            sqlx::query("INSERT INTO role_permission (role_id, verb, resource) SELECT id, 'invoke', $1 FROM role WHERE name = 'unverified-ceiling'")
                .bind(resource)
                .execute(&pool)
                .await
                .unwrap();
        }
        let mut users = Vec::new();
        for i in 0..channels {
            users.push(seed_channel(&pool, &chan(i)).await);
        }
        Rig {
            url,
            pool,
            stub,
            ring: kubeclaw_broker::KeyRing::generate("k1").to_json().unwrap(),
            users,
            callee,
            reps: Vec::new(),
            ids: Vec::new(),
            adapters: Vec::new(),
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
            ("KUBECLAW_UNSTABLE_RECOVERY_TICK_MS".into(), "500".into()),
            ("KUBECLAW_GATEWAY_ALLOWED_MODELS".into(), MODEL.into()),
        ];
        e.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        e
    }

    /// Starts a ready replica on `url` (`extra` applied last); returns its index. `active` false starts a single-mode coordinator.
    async fn launch_on(&mut self, url: &str, active: bool, extra: &[(&str, &str)]) -> usize {
        let env = self.env(extra);
        let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let c = if active {
            Coordinator::launch_active_sharing(url, &env, &self.ring)
        } else {
            Coordinator::launch_sharing(url, &env, &self.ring)
        };
        // Pushed before the readiness wait, so a replica that never gets ready still has its log printed.
        self.reps.push(c);
        let at = self.reps.len() - 1;
        self.reps[at].wait_ready(START);
        let id = replica_id(&self.pool, &self.reps[at].grpc).await;
        until("the replica's ready_since", || async {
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
        self.ids.push(id);
        at
    }

    async fn launch(&mut self, extra: &[(&str, &str)]) -> usize {
        let url = self.url.clone();
        self.launch_on(&url, true, extra).await
    }

    /// An adapter session of channel `ch` on replica `at`; returns its index in `adapters`.
    async fn adapter(&mut self, at: usize, ch: usize) -> usize {
        self.adapters
            .push(connect(&self.reps[at].grpc, &chan(ch)).await);
        self.adapters.len() - 1
    }

    /// The turn row of conversation `conv` of channel `ch` (the newest, when there are several).
    async fn turn(&self, ch: usize, conv: &str) -> Option<TurnFacts> {
        sqlx::query_as::<_, (Uuid, String, Option<String>, Uuid, i32, i32)>(
            "SELECT id, state, end_reason, owner_instance, execution, resume_count FROM turn \
             WHERE channel_instance_id = $1 AND conversation_ref = $2 ORDER BY created_at DESC LIMIT 1",
        )
        .bind(chan(ch))
        .bind(conv)
        .fetch_optional(&self.pool)
        .await
        .unwrap()
        .map(|(id, state, end_reason, owner, execution, resume_count)| TurnFacts {
            id,
            state,
            end_reason,
            owner,
            execution,
            resume_count,
        })
    }

    /// Waits until the turn of `conv` on channel `ch` is `running` on replica `at`.
    async fn running_on(&self, ch: usize, conv: &str, at: usize) -> TurnFacts {
        let owner = self.ids[at];
        until("the turn runs on the replica", || async {
            self.turn(ch, conv)
                .await
                .filter(|t| t.state == "running" && t.owner == owner)
        })
        .await
    }

    /// A real inbound turn of channel `ch`, conversation `conv`, through adapter `ad`, held in the model on replica `at`.
    async fn hold(&self, ad: usize, ch: usize, conv: &str, at: usize) -> TurnFacts {
        let calls = self.stub.calls();
        let dials = self.callee.as_ref().map_or(0, McpStub::dialled);
        send_inbound(&self.adapters[ad], conv, &format!("k-{conv}")).await;
        self.stub.wait_calls(calls + 1).await;
        if let Some(callee) = &self.callee {
            until("the turn's call is parked in the capability", || async {
                (callee.dialled() > dials).then_some(())
            })
            .await;
        }
        self.running_on(ch, conv, at).await
    }

    /// A delegation of the turn's call in flight: the one its capability call carried (only a rig that holds turns in a call has any).
    async fn token(&self, turn: &TurnFacts) -> String {
        let callee = self
            .callee
            .as_ref()
            .expect("a rig that holds its turns in a call");
        let ring = kubeclaw_broker::KeyRing::from_json(&self.ring).unwrap();
        until("a call of the turn is in flight", || async {
            callee.delegations().into_iter().rev().find(|d| {
                ring.verify_delegation(d).is_ok_and(|c| {
                    c.turn_id.as_deref() == Some(turn.id.to_string().as_str())
                        && c.epoch.unwrap_or(0) == turn.execution
                })
            })
        })
        .await
    }

    /// A `POST /v1/messages` of a test through replica `via`.
    async fn message(&self, via: usize, token: &str) -> GatewayReply {
        let body = json!({"model": MODEL, "max_tokens": 10, "messages": [{"role": "user", "content": MARKER}]});
        gateway_post(&self.reps[via].gateway, "/v1/messages", token, &body, &[]).await
    }

    fn n(&self, at: usize, series: &str) -> f64 {
        count(&self.reps[at], series)
    }

    /// `(draining_since IS NOT NULL, stopped_at IS NOT NULL)` of replica `at`'s row.
    async fn row_flags(&self, at: usize) -> (bool, bool) {
        sqlx::query_as(
            "SELECT draining_since IS NOT NULL, stopped_at IS NOT NULL FROM coordinator_instance WHERE id = $1",
        )
        .bind(self.ids[at])
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    /// SIGTERM to replica `at`, then waits until `/readyz` answers 503 `draining` and its row has `draining_since` (still running).
    async fn drain(&mut self, at: usize) {
        self.reps[at].sigterm();
        let blob = self.reps[at].blob.clone();
        until("readyz answers 503 draining", || {
            let gone = self.reps[at].exited();
            assert!(
                gone.is_none(),
                "replica {at} exited during the drain: {gone:?}"
            );
            std::future::ready(
                matches!(http_get(&blob, "/readyz"), Some((503, b)) if b == "draining")
                    .then_some(()),
            )
        })
        .await;
        until("the row has draining_since", || async {
            self.row_flags(at).await.0.then_some(())
        })
        .await;
    }
}

/// A channel instance with its user, the grants a held turn and a gateway call of that turn need; returns the user.
async fn seed_channel(pool: &PgPool, ch: &str) -> Uuid {
    use kubeclaw_test_support::fixtures::grant_role;
    let user = insert_instance_and_user(pool, ch).await;
    for resource in ["llm:messages", "capability:rag"] {
        grant_role(pool, "user", &user.to_string(), resource).await;
        grant_role(pool, "channel_instance", ch, resource).await;
    }
    user
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sigterm_on_an_active_replica_drains_hands_queued_rows_to_the_peer_and_stops_after_its_running_turn(
) {
    let _s = SERIAL.lock().await;
    let mut r = Rig::new(1).await;
    let a = r
        .launch(&[("KUBECLAW_COORDINATOR_DRAIN_SECONDS", "30")])
        .await;
    let b = r.launch(&[]).await;
    let on_a = r.adapter(a, 0).await;
    let held = r.hold(on_a, 0, "conv-1", a).await;

    r.drain(a).await;
    assert!(
        !r.row_flags(a).await.1,
        "stopped_at is unset while draining"
    );

    // The session on A stays open (its instance has a running turn there): an inbound sent to A now is stored queued with no admitter
    // and B's recovery pass claims it; its model call arrives while A still drains.
    send_inbound(&r.adapters[on_a], "conv-2", "k-conv-2").await;
    let moved = r.running_on(0, "conv-2", b).await;
    assert_eq!(moved.execution, 1, "claimed by the peer: {moved:?}");
    r.stub.wait_calls(2).await;
    assert!(r.reps[a].exited().is_none(), "A waits for its running turn");
    let on_a_turn = r.turn(0, "conv-1").await.unwrap();
    assert_eq!(
        (on_a_turn.state.as_str(), on_a_turn.owner),
        ("running", r.ids[a]),
        "A's own turn is not handed over during the drain"
    );

    // Both held calls finish: A's turn ends on A, the moved one on B, and A's drain returns with nothing left running.
    r.stub.release(2);
    for (conv, owner) in [("conv-1", r.ids[a]), ("conv-2", r.ids[b])] {
        let t = until("the turn ends", || async {
            r.turn(0, conv).await.filter(|t| t.state == "ended")
        })
        .await;
        assert_eq!(
            (t.end_reason.as_deref(), t.owner),
            (Some("completed"), owner),
            "{conv}: {t:?}"
        );
    }
    assert_eq!(r.turn(0, "conv-1").await.unwrap().id, held.id);
    let st = r.reps[a].wait_exit(START);
    assert_eq!(st.code(), Some(0), "{st}");
    assert!(r.row_flags(a).await.1, "A's row has stopped_at");
    assert!(
        r.reps[a].log().contains(DRAIN_FINISHED),
        "A logged its drain"
    );
    assert_eq!(r.stub.calls(), 2, "one model call per turn");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_drain_that_reaches_its_window_cuts_the_turn_and_a_peer_resumes_it_once() {
    let _s = SERIAL.lock().await;
    // The first model call is held until released (never, here); every later call is answered at once.
    let mut r = Rig::with_stub(1, LlmStub::start().await).await;
    let a = r
        .launch(&[("KUBECLAW_COORDINATOR_DRAIN_SECONDS", "3")])
        .await;
    let b = r.launch(&[]).await;
    let on_a = r.adapter(a, 0).await;
    let held = r.hold(on_a, 0, "conv-1", a).await;
    assert_eq!((held.execution, held.resume_count), (0, 0));

    r.drain(a).await;
    // The held turn never ends on A: the window cuts it, A hands its lease over on the way out and exits 0.
    let st = r.reps[a].wait_exit(START);
    assert_eq!(st.code(), Some(0), "{st}");
    assert!(r.row_flags(a).await.1, "A's row has stopped_at");
    let t = until("B completes the resumed turn", || async {
        r.turn(0, "conv-1").await.filter(|t| t.state == "ended")
    })
    .await;
    assert_eq!(
        (
            t.id,
            t.end_reason.as_deref(),
            t.owner,
            t.execution,
            t.resume_count
        ),
        (held.id, Some("completed"), r.ids[b], 1, 1),
        "resumed once, by B"
    );
    assert_eq!(r.stub.calls(), 2, "A's cut call and B's one resumed call");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn active_mode_with_listener_tls_exits_70_naming_the_variables() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = PgPool::connect(&url).await.unwrap();
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (cert_path, key_path) = (dir.path().join("tls.crt"), dir.path().join("tls.key"));
    std::fs::write(&cert_path, cert.cert.pem()).unwrap();
    std::fs::write(&key_path, cert.key_pair.serialize_pem()).unwrap();
    let (cert_s, key_s) = (cert_path.to_str().unwrap(), key_path.to_str().unwrap());
    let absent = dir.path().join("absent.pem");
    let missing = absent.to_str().unwrap();
    const CERT: &str = "KUBECLAW_LISTENER_TLS_CERT_FILE";
    const KEY: &str = "KUBECLAW_LISTENER_TLS_KEY_FILE";
    // A valid pair, each half alone, and an unreadable file: the refusal runs before the config loader reads or checks the files.
    let cases: [(&str, Vec<(&str, &str)>); 4] = [
        ("a valid pair", vec![(CERT, cert_s), (KEY, key_s)]),
        ("the cert only", vec![(CERT, cert_s)]),
        ("the key only", vec![(KEY, key_s)]),
        ("an unreadable cert", vec![(CERT, missing), (KEY, key_s)]),
    ];
    for (case, env) in cases {
        let mut c = Coordinator::launch_active_with(&url, &env);
        let st = c.wait_exit(START);
        let log = c.log();
        assert_eq!(st.code(), Some(70), "{case}: {st}\n{log}");
        for var in [CERT, KEY] {
            assert!(log.contains(var), "{case}: the error names {var}\n{log}");
        }
        assert!(
            !log.contains("TLS enabled"),
            "{case}: refused before the files are loaded\n{log}"
        );
        // Refused before any database access: no replica row was ever registered.
        let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM coordinator_instance")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, 0, "{case}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_single_mode_sigterm_with_a_drain_value_has_no_drain() {
    let _s = SERIAL.lock().await;
    let mut r = Rig::new(1).await;
    let url = r.url.clone();
    let s = r
        .launch_on(&url, false, &[("KUBECLAW_COORDINATOR_DRAIN_SECONDS", "30")])
        .await;
    assert!(
        r.reps[s].log().contains(SINGLE_DRAIN_LINE),
        "the INFO line names the ignored value\n{}",
        r.reps[s].log()
    );
    let on_s = r.adapter(s, 0).await;
    r.hold(on_s, 0, "conv-1", s).await;

    // A held turn would keep an active replica draining for 30 s; single mode cuts it at exit, as before R11. The bound is the fixed
    // tail (5 + 20 + 3 = 28 s), which is below the 30 s value: an exit inside it is no drain.
    let sent = std::time::Instant::now();
    r.reps[s].sigterm();
    let st = r.reps[s].wait_exit(Duration::from_secs(28));
    assert_eq!(st.code(), Some(0), "{st}");
    assert!(sent.elapsed() < Duration::from_secs(28));
    let log = r.reps[s].log();
    assert!(!log.contains(DRAIN_FINISHED), "no drain ran\n{log}");
    assert_eq!(
        log.matches(SINGLE_DRAIN_LINE).count(),
        1,
        "one INFO line\n{log}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_forwarded_call_through_a_draining_replica_still_reaches_the_owner() {
    let _s = SERIAL.lock().await;
    let mut r = Rig::new_in_call(2).await;
    let a = r.launch(&[]).await;
    let b = r
        .launch(&[("KUBECLAW_COORDINATOR_DRAIN_SECONDS", "60")])
        .await;
    let on_a = r.adapter(a, 0).await;
    let on_b = r.adapter(b, 1).await;
    let owned = r.hold(on_a, 0, "conv-1", a).await;
    // B's own held turn keeps B in its drain for the whole test.
    r.hold(on_b, 1, "conv-1", b).await;
    r.drain(b).await;

    let (a_ok, b_fwd) = (r.n(a, MSG_OK), r.n(b, FWD_OK));
    let reply = r.message(b, &r.token(&owned).await).await;
    assert_eq!(reply.status, 200, "{}", reply.text);
    assert_eq!(r.n(b, FWD_OK), b_fwd + 1.0, "B forwarded it");
    until("A counts the served call", || async {
        (r.n(a, MSG_OK) == a_ok + 1.0).then_some(())
    })
    .await;
    assert_eq!(r.stub.marked_calls(), 1, "one upstream request");
    assert!(r.reps[b].exited().is_none(), "B is still draining");
    assert!(
        matches!(http_get(&r.reps[b].blob, "/readyz"), Some((503, body)) if body == "draining"),
        "B still answers draining"
    );
}

/// The connections of one replica on the database, by `application_name` (the observer excluded by role).
type Budget = BTreeMap<String, i64>;

/// The names a coordinator's connections may carry (Task 13): the pool and the five dedicated ones.
const POOL_NAME: &str = "kubeclaw-coordinator";
const DEDICATED: [&str; 5] = [
    "kubeclaw-readiness",
    "kubeclaw-instance-lock",
    "kubeclaw-leader",
    "kubeclaw-signal-bus",
    "kubeclaw-lock-probe",
];

/// A login role of its own per replica, so `pg_stat_activity.usename` tells the replicas apart (they share 127.0.0.1, and the test
/// database is reached through a port proxy, so the client port cannot). Superuser like the fixture's own role: nothing else changes.
async fn replica_role(pool: &PgPool, url: &str) -> (String, String) {
    let role = format!("kc_pool_{}", Uuid::new_v4().simple());
    sqlx::query(&format!(
        "CREATE ROLE {role} LOGIN SUPERUSER PASSWORD 'postgres'"
    ))
    .execute(pool)
    .await
    .unwrap();
    let rest = url
        .strip_prefix("postgres://postgres:")
        .expect("the fixture URL names the postgres role");
    (role.clone(), format!("postgres://{role}:{rest}"))
}

/// Drops the [`replica_role`] roles when the test ends, passed or failed (roles belong to the cluster, not to the test database). Never
/// panics: a failure leaves a role behind and says so.
struct Roles {
    url: String,
    names: Vec<String>,
}

impl Drop for Roles {
    fn drop(&mut self) {
        let (url, names) = (self.url.clone(), std::mem::take(&mut self.names));
        let dropped = std::thread::spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            rt.block_on(async {
                let Ok(pool) = PgPool::connect(&url).await else {
                    eprintln!("could not connect to drop the roles {names:?}");
                    return;
                };
                for role in names {
                    let _ = sqlx::query(
                        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE usename = $1",
                    )
                    .bind(&role)
                    .execute(&pool)
                    .await;
                    if let Err(e) = sqlx::query(&format!("DROP ROLE IF EXISTS {role}"))
                        .execute(&pool)
                        .await
                    {
                        eprintln!("dropping the role {role} failed: {e}");
                    }
                }
            });
        })
        .join();
        if dropped.is_err() {
            eprintln!("dropping the replica roles panicked");
        }
    }
}

/// Every client connection of `role` on this database, by `application_name`.
async fn budget_of(pool: &PgPool, role: &str) -> Budget {
    sqlx::query_as::<_, (String, i64)>(
        "SELECT application_name, count(*) FROM pg_stat_activity \
         WHERE datname = current_database() AND usename = $1 AND backend_type = 'client backend' GROUP BY 1",
    )
    .bind(role)
    .fetch_all(pool)
    .await
    .unwrap()
    .into_iter()
    .collect()
}

/// Asserts decision 15 on one replica's connections: only known names, the pool at most 10, each dedicated one at most 1, <= 15 in all.
fn assert_within_budget(at: usize, b: &Budget) {
    for (name, n) in b {
        if name == POOL_NAME {
            assert!(*n <= 10, "replica {at}: pool {n} > 10: {b:?}");
        } else {
            assert!(
                DEDICATED.contains(&name.as_str()),
                "replica {at}: unnamed or unknown connection {name:?}: {b:?}"
            );
            assert!(*n <= 1, "replica {at}: {n} x {name}: {b:?}");
        }
    }
    let total: i64 = b.values().sum();
    assert!(
        total <= 15,
        "replica {at}: {total} connections > pool + 5: {b:?}"
    );
}

/// Logs in `n` users with passwords (the channel users first, then new ones) on replica `at`; returns their session tokens.
async fn sessions(r: &Rig, at: usize, n: usize) -> Vec<String> {
    let mut ids: Vec<Uuid> = r.users.clone();
    for i in ids.len()..n {
        ids.push(
            common::insert_user(&r.pool, &format!("watcher-{i}"))
                .await
                .0,
        );
    }
    let mut tokens = Vec::new();
    for id in ids.into_iter().take(n) {
        seed_password(&r.pool, kubeclaw_store::PrincipalId(id)).await;
        let name: String = sqlx::query_scalar(r#"SELECT username FROM "user" WHERE id = $1"#)
            .bind(id)
            .fetch_one(&r.pool)
            .await
            .unwrap();
        tokens.push(common::http_login(r.reps[at].admin.parse().unwrap(), &name, PASSWORD).await);
    }
    tokens
}

/// `GET /v1/activity/turns` on replica `at`: the status.
async fn activity_list(r: &Rig, at: usize, token: &str) -> u16 {
    reqwest::Client::new()
        .get(format!("http://{}/v1/activity/turns", r.reps[at].admin))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

const REPLICAS: usize = 3;
const TURNS_PER_REPLICA: usize = 4;
const STREAMS: usize = 20;
/// Approval streams are capped at 4 per principal per replica (`admin::sse::MAX_STREAMS_PER_PRINCIPAL`): 5 users, 4 streams each, spread
/// over the replicas, is at most 2 per principal on any one.
const WATCHERS: usize = 5;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn three_replicas_under_load_stay_within_pool_plus_five_and_never_starve() {
    let _s = SERIAL.lock().await;
    let mut r = Rig::new_in_call(REPLICAS).await;
    // Declared after the rig, so dropped first: while the database is still there.
    let mut roles = Roles {
        url: r.url.clone(),
        names: Vec::new(),
    };
    for at in 0..REPLICAS {
        let (role, url) = replica_role(&r.pool, &r.url).await;
        let drain: &[(&str, &str)] = if at == REPLICAS - 1 {
            &[("KUBECLAW_COORDINATOR_DRAIN_SECONDS", "120")]
        } else {
            &[]
        };
        let mut env = vec![("KUBECLAW_DB_MAX_CONNECTIONS", "10")];
        env.extend_from_slice(drain);
        roles.names.push(role.clone());
        r.launch_on(&url, true, &env).await;
    }
    // 12 held turns: 4 conversations of each replica's own channel, all held at once (each in a parked capability call).
    let mut held = Vec::new();
    for at in 0..REPLICAS {
        let ad = r.adapter(at, at).await;
        for k in 0..TURNS_PER_REPLICA {
            let conv = format!("conv-{k}");
            held.push((at, conv.clone(), r.hold(ad, at, &conv, at).await));
        }
    }
    assert_eq!(r.stub.calls(), REPLICAS * TURNS_PER_REPLICA);
    // 20 approval event streams, open for the rest of the test.
    let tokens = sessions(&r, 0, WATCHERS).await;
    let mut streams = Vec::new();
    for s in 0..STREAMS {
        let at = s % REPLICAS;
        let token = &tokens[s % WATCHERS];
        let sse = Sse::open(
            r.reps[at].admin.parse().unwrap(),
            token,
            "/v1/approval-events",
        )
        .await
        .unwrap_or_else(|(status, v)| panic!("stream {s} on replica {at}: {status} {v}"));
        streams.push(sse);
    }
    // The last replica drains: its held turns keep it draining (120 s window) for the rest of the test.
    r.drain(REPLICAS - 1).await;

    // Nothing starves while the load is held: every replica, the draining one included, answers a list read and a gateway call.
    for (at, token) in tokens.iter().enumerate().take(REPLICAS) {
        assert_eq!(
            activity_list(&r, at, token).await,
            200,
            "replica {at}: activity list"
        );
        let (_, _, turn) = held.iter().find(|(o, _, _)| *o == at).unwrap();
        let reply = r.message(at, &r.token(turn).await).await;
        assert_eq!(
            reply.status, 200,
            "replica {at}: gateway call: {}",
            reply.text
        );
    }
    assert_eq!(r.stub.marked_calls(), REPLICAS);
    for (at, role) in roles.names.iter().enumerate() {
        let in_use = r.reps[at].metric(POOL_IN_USE).expect("the pool gauge");
        assert!(
            in_use < 10.0,
            "replica {at}: {in_use} pool connections in use"
        );
        let b = budget_of(&r.pool, role).await;
        assert!(b.contains_key(POOL_NAME), "replica {at}: {b:?}");
        assert_within_budget(at, &b);
        eprintln!("replica {at}: {b:?}, pool in use {in_use}");
    }
    let held_now: i64 = sqlx::query_scalar("SELECT count(*) FROM turn WHERE state = 'running'")
        .fetch_one(&r.pool)
        .await
        .unwrap();
    assert_eq!(
        held_now as usize,
        REPLICAS * TURNS_PER_REPLICA,
        "every turn is still held"
    );
    assert!(
        r.reps[REPLICAS - 1].exited().is_none(),
        "the draining replica is still up"
    );

    drop(streams);
    for c in &mut r.reps {
        c.kill9();
    }
}

// ---- Postgres not accepting connections yet at an active start (R11b fix wave, I2) ----

/// The WARN line an active replica logs while Postgres answers `57P03` (the same cadence as single mode's singleton-lock wait).
const NOT_YET_LINE: &str = "cannot connect to the database yet; retrying";

/// A Postgres stand-in on its own port: while `starting` is set it answers every startup with `57P03 cannot_connect_now` ("the
/// database system is starting up", what a restarting or recovering Postgres says) and counts it; once cleared it forwards every
/// new connection to the real database. The test flips it, so the order is forced, not timed.
struct StartingPostgres {
    url: String,
    starting: std::sync::Arc<std::sync::atomic::AtomicBool>,
    refused: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for StartingPostgres {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl StartingPostgres {
    async fn new(real_url: &str) -> StartingPostgres {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::Arc;
        let real: sqlx::postgres::PgConnectOptions = real_url.parse().unwrap();
        let real_addr = format!("{}:{}", real.get_host(), real.get_port());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let url = real_url.replace(&real_addr, &format!("127.0.0.1:{port}"));
        let starting = Arc::new(AtomicBool::new(true));
        let refused = Arc::new(AtomicUsize::new(0));
        let (s, n) = (starting.clone(), refused.clone());
        let task = tokio::spawn(async move {
            while let Ok((mut a, _)) = listener.accept().await {
                let (s, n, to) = (s.clone(), n.clone(), real_addr.clone());
                tokio::spawn(async move {
                    if s.load(Ordering::SeqCst) {
                        if answer_starting_up(&mut a).await.is_ok() {
                            n.fetch_add(1, Ordering::SeqCst);
                        }
                    } else if let Ok(mut b) = tokio::net::TcpStream::connect(to).await {
                        let _ = tokio::io::copy_bidirectional(&mut a, &mut b).await;
                    }
                });
            }
        });
        StartingPostgres {
            url,
            starting,
            refused,
            task,
        }
    }

    fn refused(&self) -> usize {
        self.refused.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn accept_connections(&self) {
        self.starting
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Reads the client's startup (answering an SSL or GSS request with `N` first), then sends a FATAL `57P03` ErrorResponse and closes.
async fn answer_starting_up(s: &mut tokio::net::TcpStream) -> std::io::Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    loop {
        let len = s.read_u32().await? as usize;
        let mut body = vec![0u8; len.saturating_sub(4)];
        s.read_exact(&mut body).await?;
        let code = body
            .get(..4)
            .map(|c| u32::from_be_bytes(c.try_into().unwrap()));
        // 80877103: SSLRequest, 80877104: GSSENCRequest. Anything else is the StartupMessage.
        if matches!(code, Some(80877103 | 80877104)) {
            s.write_all(b"N").await?;
            continue;
        }
        break;
    }
    let mut fields = Vec::new();
    for (tag, value) in [
        (b'S', "FATAL"),
        (b'V', "FATAL"),
        (b'C', "57P03"),
        (b'M', "the database system is starting up"),
    ] {
        fields.push(tag);
        fields.extend_from_slice(value.as_bytes());
        fields.push(0);
    }
    fields.push(0);
    let mut msg = vec![b'E'];
    msg.extend_from_slice(&(fields.len() as u32 + 4).to_be_bytes());
    msg.extend_from_slice(&fields);
    s.write_all(&msg).await?;
    s.shutdown().await
}

/// Waits until `c` has been refused at least `n` times and logged the WARN line; panics with the log if the process exits first.
async fn wait_refused(pg: &StartingPostgres, c: &mut Coordinator, n: usize) {
    until("the replica retried a refused start", || {
        if let Some(st) = c.exited() {
            panic!(
                "the replica exited while Postgres was starting up: {st}\n{}",
                c.log()
            );
        }
        std::future::ready((pg.refused() >= n && c.log().contains(NOT_YET_LINE)).then_some(()))
    })
    .await;
}

/// Like single mode's singleton-lock wait: an active replica whose Postgres is still starting up (`57P03`) waits on the poll with a WARN
/// line instead of exiting 1, and starts once Postgres accepts connections.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_active_replica_waits_for_a_starting_postgres_and_then_starts() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let pg = StartingPostgres::new(&url).await;
    let mut c = Coordinator::launch_active(&pg.url);
    // Two refusals: the second is a retry on the poll, so the first did not end the process.
    wait_refused(&pg, &mut c, 2).await;
    pg.accept_connections();
    c.wait_ready(START);
    let log = c.log();
    assert_eq!(
        log.matches(NOT_YET_LINE).count(),
        1,
        "one WARN line per 30 s\n{log}"
    );
}

/// A signal while an active replica waits for a starting Postgres exits 0, as single mode does while it waits for the singleton lock.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_signal_while_an_active_replica_waits_for_postgres_exits_0() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let pg = StartingPostgres::new(&url).await;
    let mut c = Coordinator::launch_active(&pg.url);
    wait_refused(&pg, &mut c, 1).await;
    c.sigterm();
    let st = c.wait_exit(START);
    assert_eq!(st.code(), Some(0), "{st}\n{}", c.log());
}

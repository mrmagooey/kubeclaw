use kubeclaw_coordinator::ids::TurnId;
use kubeclaw_coordinator::schedule::handle_schedule_turn;
use kubeclaw_coordinator::turn::TurnContext;
use kubeclaw_store::conversation::load_or_create_conversation;
use kubeclaw_store::PrincipalId;
use sqlx::postgres::PgConnectOptions;
use sqlx::PgPool;
use testcontainers_modules::{postgres::Postgres, testcontainers::runners::AsyncRunner};
use uuid::Uuid;

/// One Postgres container, shared by every test in this binary.
///
/// The original design started a fresh testcontainers Postgres per test.
/// Under parallel `cargo test` (the default), 7-8 concurrent `docker run`s
/// contend for something on the host and a random subset blow the
/// testcontainers 60s startup timeout -- a different test fails on every
/// run, the textbook signature of resource contention rather than a product
/// defect (confirmed: `--test-threads=1` was consistently green). One
/// container removes the contention.
///
/// Isolation is per-Postgres-*schema*, not just per-row unique keys: several
/// queries this module exercises (`due_schedules` in particular) have no
/// per-caller WHERE clause at all -- they scan every due row in the
/// connection's search_path. Two tests sharing one schema could each fire
/// the other's "due now" schedule out from under it. Giving every test its
/// own schema (via `search_path`) makes that structurally impossible: each
/// test's connection only ever sees its own tables, on the same shared
/// container, so tests stay parallel-safe without becoming
/// container-safe-by-luck.
///
/// ponytail: a `OnceCell` + one bootstrap `CREATE EXTENSION` is the whole
/// fix; no need for a container-pool crate or a `#[ctor]`-style global
/// fixture. Upgrade path: if a future test needs to see another test's
/// rows on purpose, that test doesn't belong in this shared-container model
/// and should get its own container back.
static SHARED_PG: tokio::sync::OnceCell<(
    testcontainers_modules::testcontainers::ContainerAsync<Postgres>,
    String,
)> = tokio::sync::OnceCell::const_new();

async fn shared_base_url() -> &'static str {
    let (_container, url) = SHARED_PG
        .get_or_init(|| async {
            let container = Postgres::default()
                .start()
                .await
                .expect("start postgres container");
            let port = container
                .get_host_port_ipv4(5432)
                .await
                .expect("mapped port");
            let url = format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres");

            // pgcrypto (for gen_random_uuid(), used throughout the schema
            // migrations) is installed once, explicitly into `public`,
            // regardless of which test's schema happens to run migrations
            // first. Every test's search_path includes `public` as a
            // fallback below, so this makes gen_random_uuid() visible to
            // every schema without each one reinstalling the extension.
            let bootstrap = PgPool::connect(&url)
                .await
                .expect("bootstrap-connect to test postgres");
            sqlx::query("CREATE EXTENSION IF NOT EXISTS pgcrypto SCHEMA public")
                .execute(&bootstrap)
                .await
                .expect("create pgcrypto extension");
            bootstrap.close().await;

            (container, url)
        })
        .await;
    url
}

/// A fresh, empty, fully-migrated schema on the shared container -- this
/// test's private namespace. Each caller gets a distinct schema name, so
/// concurrent tests never see each other's tables.
async fn test_pool() -> PgPool {
    let base_url = shared_base_url().await;
    let schema = format!("test_{}", Uuid::new_v4().simple());

    let bootstrap = PgPool::connect(base_url)
        .await
        .expect("bootstrap-connect to test postgres");
    sqlx::query(&format!(r#"CREATE SCHEMA "{schema}""#))
        .execute(&bootstrap)
        .await
        .expect("create test schema");
    bootstrap.close().await;

    let opts: PgConnectOptions = base_url
        .parse::<PgConnectOptions>()
        .expect("parse shared postgres url")
        .options([("search_path", format!("{schema},public"))]);
    let pool = PgPool::connect_with(opts)
        .await
        .expect("connect to test postgres schema");
    kubeclaw_store::run_migrations(&pool)
        .await
        .expect("run migrations");
    pool
}

async fn insert_user(pool: &PgPool, username: &str) -> PrincipalId {
    let id = Uuid::new_v4();
    sqlx::query(
        r#"INSERT INTO "user" (id, username, email, status) VALUES ($1, $2, $3, 'active')"#,
    )
    .bind(id)
    .bind(username)
    .bind(format!("{username}@example.com"))
    .execute(pool)
    .await
    .expect("insert user");
    PrincipalId(id)
}

/// Registers a channel type and instance in one call -- every test in this
/// file needs a real `channel_instance` row (`channel_instance.type` FKs to
/// `channel_manifest.type`; see crates/store/tests/migrations.rs for the
/// same two-step insert).
async fn insert_channel(pool: &PgPool, instance_id: &str) {
    sqlx::query(
        r#"INSERT INTO channel_manifest (type, image, credential_mode, verification)
           VALUES ('test-channel',
                   'ghcr.io/kubeclaw/test-channel@sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc',
                   'brokered', 'oidc_jwt')
           ON CONFLICT (type) DO NOTHING"#,
    )
    .execute(pool)
    .await
    .expect("insert channel_manifest");
    sqlx::query(
        "INSERT INTO channel_instance (id, type, config) VALUES ($1, 'test-channel', '{}'::jsonb)",
    )
    .bind(instance_id)
    .execute(pool)
    .await
    .expect("insert channel_instance");
}

/// Inserts a principal-scoped `quota_bucket` row for `kind`, with no
/// refill (`refill_per_second = 0.0`) so a test can drive it to exhaustion
/// deterministically -- no accrued credit ever masks the deny.
async fn insert_principal_bucket(pool: &PgPool, principal: Uuid, kind: &str, capacity: f64) {
    sqlx::query(
        "INSERT INTO quota_bucket (principal, channel_instance_id, kind, tokens, capacity, refill_per_second, updated_at) \
         VALUES ($1, NULL, $2, $3::float8::numeric, $3::float8::numeric, 0.0, now())",
    )
    .bind(principal)
    .bind(kind)
    .bind(capacity)
    .execute(pool)
    .await
    .expect("insert principal quota_bucket");
}

#[tokio::test]
async fn schedule_turn_pins_principal_conversation_and_channel_from_turn_context_not_arguments() {
    let pool = test_pool().await;

    let real_principal = insert_user(&pool, "real-user").await;
    let attacker_principal = insert_user(&pool, "someone-else").await;
    insert_channel(&pool, "the-real-channel").await;
    let conversation = load_or_create_conversation(&pool, "the-real-channel", "the-real-conv")
        .await
        .expect("load_or_create_conversation");

    let ctx = TurnContext {
        conversation,
        principal: real_principal,
        channel_instance: "the-real-channel".to_string(),
        conversation_ref: "the-real-conv".to_string(),
        turn_id: TurnId("turn-1".to_string()),
    };

    // The model's tool-call arguments try to smuggle a different principal,
    // conversation and channel through the very fields the tool schema
    // exposes as free-form JSON. `at` is set to "now" so the resulting
    // schedule is immediately due, which lets this test inspect it via
    // `due_schedules` without depending on any cron-parsing behaviour.
    let now = chrono::Utc::now();
    let injected_args = serde_json::json!({
        "payload": "check the fare",
        "at": now.to_rfc3339(),
        "principal": attacker_principal.0.to_string(),
        "conversation_ref": "an-attacker-controlled-conversation",
        "channel_instance": "an-attacker-controlled-channel",
    });

    let result = handle_schedule_turn(&pool, &ctx, injected_args)
        .await
        .expect("handle_schedule_turn must succeed despite the extra fields");
    let schedule_id = result["schedule_id"]
        .as_str()
        .expect("result must carry a schedule_id");

    let due = kubeclaw_store::schedule::due_schedules(&pool, now + chrono::Duration::seconds(1))
        .await
        .expect("due_schedules");
    let row = due
        .iter()
        .find(|r| r.id.0.to_string() == schedule_id)
        .expect("the created schedule must be due");

    // This is the assertion the whole feature exists for: the row carries
    // the TURN's identity, never the arguments'.
    assert_eq!(
        row.principal, real_principal,
        "principal must be pinned from TurnContext, never taken from tool arguments"
    );
    assert_ne!(row.principal, attacker_principal);
    assert_eq!(row.channel_instance, "the-real-channel");
    assert_eq!(row.conversation_ref, "the-real-conv");
    assert_eq!(row.payload, "check the fare");
}

/// Review fix 1: quota must gate schedule CREATION, not just firing.
/// Positive control first (a call that succeeds while the bucket still has
/// tokens), so this cannot pass against an implementation that denies
/// everything -- only against one that denies once, and only once, quota is
/// exhausted.
#[tokio::test]
async fn schedule_create_is_denied_once_quota_is_exhausted_with_a_positive_control() {
    let pool = test_pool().await;
    let principal = insert_user(&pool, "quota-create-user").await;
    insert_channel(&pool, "quota-create-channel").await;
    let conversation = load_or_create_conversation(&pool, "quota-create-channel", "quota-conv")
        .await
        .expect("load_or_create_conversation");
    // Capacity 1, zero refill: exactly one schedule_create call is allowed,
    // ever, for this principal.
    insert_principal_bucket(&pool, principal.0, "schedule_create", 1.0).await;

    let ctx = TurnContext {
        conversation,
        principal,
        channel_instance: "quota-create-channel".to_string(),
        conversation_ref: "quota-conv".to_string(),
        turn_id: TurnId("turn-quota-create".to_string()),
    };
    let now = chrono::Utc::now();
    let args = |payload: &str| serde_json::json!({ "payload": payload, "at": now.to_rfc3339() });

    // Positive control: the bucket starts full, so the first call succeeds.
    handle_schedule_turn(&pool, &ctx, args("first"))
        .await
        .expect("first schedule_turn call must succeed while quota remains");

    // The bucket is now empty and never refills: the second call must be
    // denied, as an error the model sees, and must not create a row.
    let err = handle_schedule_turn(&pool, &ctx, args("second"))
        .await
        .expect_err("second schedule_turn call must be denied once quota is exhausted");
    assert!(
        err.to_string().contains("quota exceeded"),
        "error must name quota, not fail for an unrelated reason: {err}"
    );

    let schedule_count: i64 = sqlx::query_scalar("SELECT count(*) FROM schedule")
        .fetch_one(&pool)
        .await
        .expect("count schedule rows");
    assert_eq!(
        schedule_count, 1,
        "the denied call must not have created a second schedule row"
    );
}

use kubeclaw_coordinator::jobs::FakeJobRunner;
use kubeclaw_coordinator::llm::{CompletionRequest, CompletionStream, FakeLlm, StreamEvent};
use kubeclaw_coordinator::schedule::{fire_due_schedules, run_scheduler, FireOutcome};
use kubeclaw_coordinator::turn::{OutboundSink, TurnDeps};
use kubeclaw_coordinator::LlmProvider;
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_store::schedule::create_schedule;
use std::collections::HashMap;
use std::sync::Arc;

/// A no-op `OutboundSink`. None of the fire-time tests below inspect what
/// was sent to a channel -- they assert on `FireOutcome` and on database
/// state (`authz_audit`, `schedule.failed_reason`) -- so this only needs to
/// satisfy `TurnDeps`'s field, not record anything. `bind_turn` is
/// deliberately also a no-op: `send_end` below always answers
/// `UnknownInstance`, the honest answer for a sink that never tracked any
/// binding, matching a channel this test fixture never claims is
/// connected.
#[derive(Default)]
struct NoopSink;

#[async_trait::async_trait]
impl OutboundSink for NoopSink {
    fn bind_turn(&self, _turn_id: &str, _instance_id: &str) {}
    async fn send_start(&self, _turn_id: &str, _conversation_ref: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn send_chunk(&self, _turn_id: &str, _text_delta: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn send_end(
        &self,
        _turn_id: &str,
        _text: &str,
        _error: Option<String>,
    ) -> anyhow::Result<kubeclaw_coordinator::RouteOutcome> {
        Ok(kubeclaw_coordinator::RouteOutcome::UnknownInstance)
    }
}

async fn grant_role(
    pool: &PgPool,
    subject_kind: &str,
    subject_id: &str,
    verb: &str,
    resource: &str,
) {
    let role_id = Uuid::new_v4();
    sqlx::query("INSERT INTO role (id, name) VALUES ($1, $2)")
        .bind(role_id)
        .bind(format!("test-role-{role_id}"))
        .execute(pool)
        .await
        .expect("insert role");
    sqlx::query("INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, $2, $3)")
        .bind(role_id)
        .bind(verb)
        .bind(resource)
        .execute(pool)
        .await
        .expect("insert role_permission");
    sqlx::query("INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, $2, $3)")
        .bind(role_id)
        .bind(subject_kind)
        .bind(subject_id)
        .execute(pool)
        .await
        .expect("insert role_binding");
}

/// A `TurnDeps` wired for these tests: a real `SqlPolicyEngine` against the
/// same test database (fire-time authorization must be real, per M2a §6.2),
/// a `FakeLlm` scripted to answer exactly one turn, and a `FakeJobRunner`
/// that need not run any tools for these tests.
///
/// Deviates from the brief's sample in two ways forced by the real,
/// already-committed types (standing instruction: a real constraint
/// outranks a fixture sample when they disagree):
/// - `FakeJobRunner` has no `Default` impl (`crates/coordinator/src/jobs/fake.rs`
///   only exposes `new(HashMap<String, JobResult>)`); `new(HashMap::new())`
///   is the equivalent empty runner.
/// - `TurnDeps` (`crates/coordinator/src/turn/mod.rs`) has four more fields
///   than the brief's sample constructs -- `outbound`, `builtins`, `model`,
///   `context_window_tokens` -- because `run_turn` needs all of them.
///   `outbound` gets the `NoopSink` above; `builtins` is empty (these tests
///   never call `schedule_turn` mid-turn); `model`/`context_window_tokens`
///   are arbitrary but valid.
fn test_deps(pool: PgPool) -> TurnDeps {
    TurnDeps {
        policy: Arc::new(SqlPolicyEngine::new(pool.clone())),
        llm: Arc::new(FakeLlm::scripted(vec![vec![
            StreamEvent::TextDelta("the fare is unchanged".to_string()),
            StreamEvent::End {
                stop_reason: "end_turn".to_string(),
            },
        ]])),
        jobs: Arc::new(FakeJobRunner::new(HashMap::new())),
        outbound: Arc::new(NoopSink),
        builtins: vec![],
        capabilities: Arc::new(kubeclaw_coordinator::FakeCapability::new(
            vec![],
            HashMap::new(),
        )),
        keyring: None,
        capability_token_ttl: std::time::Duration::from_secs(60),
        model: "test-model".to_string(),
        context_window_tokens: 200_000,
        live_turns: Default::default(),
        oidc: None,
        matrix: None,
        signed_webhook: None,
        pool,
    }
}

/// The resource string every fire-time `authorize()` call in `fire_one`
/// checks. Exposed here so tests can grant/withhold exactly that resource.
fn schedule_resource(id: kubeclaw_store::schedule::ScheduleId) -> String {
    format!("schedule:{}", id.0)
}

async fn schedule_failed_reason(
    pool: &PgPool,
    id: kubeclaw_store::schedule::ScheduleId,
) -> Option<String> {
    sqlx::query_scalar("SELECT failed_reason FROM schedule WHERE id = $1")
        .bind(id.0)
        .fetch_one(pool)
        .await
        .expect("schedule row must exist")
}

async fn deny_audit_row_exists(pool: &PgPool, principal: PrincipalId, resource: &str) -> bool {
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM authz_audit WHERE principal = $1 AND resource = $2 AND verdict = 'deny'",
    )
    .bind(principal.0)
    .bind(resource)
    .fetch_one(pool)
    .await
    .expect("query authz_audit");
    count > 0
}

/// Baseline fixture shared by every fire-time test: an active principal
/// holding `invoke` on the schedule's own resource, a channel instance whose
/// ceiling also permits it, a conversation the schedule points at, and the
/// schedule itself, due now. Returns everything a test needs to then break
/// exactly one property.
async fn due_schedule_fixture(
    pool: &PgPool,
) -> (PrincipalId, String, kubeclaw_store::schedule::ScheduleId) {
    due_schedule_fixture_with(
        pool,
        kubeclaw_store::schedule::Trigger::OneShot(chrono::Utc::now()),
    )
    .await
}

/// `due_schedule_fixture` with the trigger chosen by the caller.
///
/// Exists for the two tests that must fire the same schedule TWICE. A
/// one-shot cannot do that and must not be made to: `advance_next_fire_at`
/// retires it to `infinity` the moment it fires, which is the correct
/// behaviour and the point of one half of Task 10's fix. Those tests are
/// about `pending_delivery` across consecutive firings, not about trigger
/// kinds, so they take a cron trigger -- the only trigger for which a
/// second occurrence exists at all.
async fn due_schedule_fixture_with(
    pool: &PgPool,
    trigger: kubeclaw_store::schedule::Trigger,
) -> (PrincipalId, String, kubeclaw_store::schedule::ScheduleId) {
    let principal = insert_user(pool, &format!("user-{}", Uuid::new_v4())).await;
    let channel = format!("channel-{}", Uuid::new_v4());
    insert_channel(pool, &channel).await;
    load_or_create_conversation(pool, &channel, "watch-conv")
        .await
        .expect("load_or_create_conversation");

    let schedule_id = create_schedule(
        pool,
        principal,
        &channel,
        "watch-conv",
        "check the fare",
        trigger,
    )
    .await
    .expect("create_schedule");

    let resource = schedule_resource(schedule_id);
    grant_role(pool, "user", &principal.0.to_string(), "invoke", &resource).await;
    grant_role(pool, "channel_instance", &channel, "invoke", &resource).await;

    (principal, channel, schedule_id)
}

async fn fire_now(
    deps: &TurnDeps,
    schedule_id: kubeclaw_store::schedule::ScheduleId,
) -> FireOutcome {
    fire_at(
        deps,
        schedule_id,
        chrono::Utc::now() + chrono::Duration::seconds(1),
    )
    .await
}

/// `fire_now` with the poll's notion of "now" chosen by the caller.
///
/// Needed by the two tests that fire the same cron schedule twice.
/// `fire_one` advances `next_fire_at` to the first occurrence strictly
/// AFTER the instant it was polled at, so firing twice against two clock
/// readings taken microseconds apart finds nothing due the second time --
/// the schedule is correctly armed for the next second, which simply has
/// not arrived. Passing explicit, well-separated instants tests the
/// `pending_delivery` behaviour those tests are actually about without
/// making them sleep in real time.
async fn fire_at(
    deps: &TurnDeps,
    schedule_id: kubeclaw_store::schedule::ScheduleId,
    when: chrono::DateTime<chrono::Utc>,
) -> FireOutcome {
    let results = fire_due_schedules(deps, when)
        .await
        .expect("fire_due_schedules");
    results
        .into_iter()
        .find(|(id, _)| *id == schedule_id)
        .map(|(_, outcome)| outcome)
        .expect("the fixture schedule must be due")
}

#[tokio::test]
async fn a_due_schedule_with_no_pending_delivery_runs() {
    // The positive control for `suppressed_while_a_prior_result_is_pending`
    // below: without this test, a scheduler that suppressed EVERY firing
    // (not just ones with a pending result) would still pass that test.
    let pool = test_pool().await;
    let (_principal, _channel, schedule_id) = due_schedule_fixture(&pool).await;
    let deps = test_deps(pool.clone());

    let outcome = fire_now(&deps, schedule_id).await;
    assert_eq!(outcome, FireOutcome::Ran);
}

#[tokio::test]
async fn suppressed_while_a_prior_result_is_pending() {
    let pool = test_pool().await;
    let (principal, _channel, schedule_id) = due_schedule_fixture(&pool).await;
    kubeclaw_store::schedule::set_pending_delivery(&pool, schedule_id, true)
        .await
        .expect("set_pending_delivery");
    let deps = test_deps(pool.clone());

    let outcome = fire_now(&deps, schedule_id).await;
    assert_eq!(outcome, FireOutcome::Suppressed);

    // Suppression is not a deny: no audit row, and the schedule is not
    // marked failed. It is an expected, routine outcome (M2a spec §6.3).
    let resource = schedule_resource(schedule_id);
    assert!(!deny_audit_row_exists(&pool, principal, &resource).await);
    assert_eq!(schedule_failed_reason(&pool, schedule_id).await, None);
}

/// Reads `pending_delivery` straight from the row -- the fixtures above only
/// ever assert on `FireOutcome`, never on this column directly, which is
/// exactly how the wedge bug (Task 10) reached a live cluster undetected.
async fn pending_delivery(pool: &PgPool, id: kubeclaw_store::schedule::ScheduleId) -> bool {
    sqlx::query_scalar("SELECT pending_delivery FROM schedule WHERE id = $1")
        .bind(id.0)
        .fetch_one(pool)
        .await
        .expect("schedule row must exist")
}

fn test_features() -> kubeclaw_proto::channel::Features {
    kubeclaw_proto::channel::Features {
        streaming: true,
        attachments: false,
        threads: false,
        reactions: false,
        max_message_bytes: 65_536,
    }
}

/// Regression test for the Task 10 defect: `set_pending_delivery(.., true)`
/// was called at exactly one production site (just above, in `fire_one`)
/// and `set_pending_delivery(.., false)` was called nowhere in production
/// code -- so a schedule fired once and every poll after that logged
/// "suppressed" forever, permanently. `suppressed_while_a_prior_result_is_
/// pending` above only ever exercises the suppression half by setting the
/// flag manually; it would still pass against the broken build, which is
/// exactly why the bug reached a live cluster undetected. This test
/// exercises the other half: a schedule that actually fires, whose result
/// is actually delivered to a live channel connection (the real
/// `ConnectionRegistry`/`RegistryOutboundSink` production stack, not a
/// fake that always claims success), and then fires again.
#[tokio::test]
async fn a_delivered_result_clears_pending_delivery_and_the_schedule_fires_again() {
    let pool = test_pool().await;
    let (_principal, channel, schedule_id) = due_schedule_fixture_with(
        &pool,
        // Every second: a recurring trigger, so a second occurrence exists
        // to fire at all. See `due_schedule_fixture_with`.
        kubeclaw_store::schedule::Trigger::Cron("* * * * * *".to_string()),
    )
    .await;

    let registry = Arc::new(kubeclaw_coordinator::ConnectionRegistry::new());
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    registry.attach(
        channel.clone(),
        test_features(),
        tx,
        "test-hash".to_string(),
    );
    let sink: Arc<dyn OutboundSink> =
        Arc::new(kubeclaw_coordinator::RegistryOutboundSink::new(registry));

    let mut deps = test_deps(pool.clone());
    deps.outbound = sink;

    let now = chrono::Utc::now();
    let first = fire_at(&deps, schedule_id, now + chrono::Duration::seconds(5)).await;
    assert_eq!(first, FireOutcome::Ran);
    assert!(
        !pending_delivery(&pool, schedule_id).await,
        "a result actually delivered to a live connection must clear pending_delivery, \
         not leave the schedule wedged"
    );
    // The live connection really did receive the OutboundEnd -- not just a
    // fake claiming it did.
    let mut saw_end = false;
    while let Ok(msg) = rx.try_recv() {
        if let Some(kubeclaw_proto::channel::coordinator_msg::Payload::OutboundEnd(_)) =
            msg.unwrap().payload
        {
            saw_end = true;
        }
    }
    assert!(
        saw_end,
        "the fixture's own channel connection must have received an OutboundEnd"
    );

    // The wedge bug's signature: this second call would return `Suppressed`
    // forever on the broken build, because nothing ever cleared the flag
    // the first fire set.
    let second = fire_at(&deps, schedule_id, now + chrono::Duration::seconds(30)).await;
    assert_eq!(
        second,
        FireOutcome::Ran,
        "once the prior result was genuinely delivered, the schedule must be able to fire again"
    );
}

/// The other half of "suppress, never supersede": a result that is only
/// `Buffered` (channel genuinely disconnected) must leave `pending_delivery`
/// set, so a disconnected channel cannot accrue unbounded LLM/Job cost from
/// a schedule that keeps firing into the void.
#[tokio::test]
async fn a_buffered_not_delivered_result_leaves_pending_delivery_set() {
    let pool = test_pool().await;
    let (_principal, channel, schedule_id) = due_schedule_fixture_with(
        &pool,
        // Every second: a recurring trigger, so a second occurrence exists
        // to fire at all. See `due_schedule_fixture_with`.
        kubeclaw_store::schedule::Trigger::Cron("* * * * * *".to_string()),
    )
    .await;

    // A channel that was connected once, then went down -- `route_end` now
    // answers `Buffered`, never `Delivered`, exactly the "genuinely
    // disconnected" case this test exists to protect.
    let registry = Arc::new(kubeclaw_coordinator::ConnectionRegistry::new());
    let (tx, rx) = tokio::sync::mpsc::channel(16);
    registry.attach(
        channel.clone(),
        test_features(),
        tx,
        "test-hash".to_string(),
    );
    registry.disconnect(&channel);
    drop(rx);
    let sink: Arc<dyn OutboundSink> =
        Arc::new(kubeclaw_coordinator::RegistryOutboundSink::new(registry));
    let mut deps = test_deps(pool.clone());
    deps.outbound = sink;

    let now = chrono::Utc::now();
    let outcome = fire_at(&deps, schedule_id, now + chrono::Duration::seconds(5)).await;
    assert_eq!(outcome, FireOutcome::Ran);
    assert!(
        pending_delivery(&pool, schedule_id).await,
        "an undelivered (never-connected) result must leave pending_delivery set"
    );

    let second = fire_at(&deps, schedule_id, now + chrono::Duration::seconds(30)).await;
    assert_eq!(
        second,
        FireOutcome::Suppressed,
        "a schedule whose only result was never delivered must stay suppressed"
    );
}

/// Fix A (final review round): a schedule's buffered result that is later
/// genuinely *redelivered* on reconnect must clear `pending_delivery` too
/// -- not just the immediate-delivery path
/// `a_delivered_result_clears_pending_delivery_and_the_schedule_fires_again`
/// above already covers. Before this fix, `ConnectionRegistry::attach`'s
/// redelivery of a buffered `OutboundEnd` was purely in-memory and never
/// reached this column: a schedule that fired once while its channel was
/// disconnected stayed `pending_delivery = true` forever, even after the
/// user genuinely received the message on reconnect -- every later
/// occurrence silently `Suppressed`, with `failed_reason` still NULL so
/// the row looked healthy and due.
#[tokio::test]
async fn a_redelivered_result_clears_pending_delivery_and_the_schedule_fires_again() {
    let pool = test_pool().await;
    let (_principal, channel, schedule_id) = due_schedule_fixture_with(
        &pool,
        // Every second: a recurring trigger, so a second occurrence exists
        // to fire at all. See `due_schedule_fixture_with`.
        kubeclaw_store::schedule::Trigger::Cron("* * * * * *".to_string()),
    )
    .await;

    let registry = Arc::new(kubeclaw_coordinator::ConnectionRegistry::new());

    // Wire the exact hook `kubeclaw-coordinator`'s `run_server` wires in
    // production (Fix A): clear `pending_delivery` for whichever
    // schedule's `last_turn_id` names the redelivered turn.
    let hook_pool = pool.clone();
    registry.set_on_redelivered(Arc::new(move |turn_id: &str| {
        let pool = hook_pool.clone();
        let turn_id = turn_id.to_string();
        tokio::spawn(async move {
            kubeclaw_store::schedule::clear_pending_delivery_by_last_turn_id(&pool, &turn_id)
                .await
                .expect("clear_pending_delivery_by_last_turn_id");
        });
    }));

    // Attach once, then disconnect -- the channel is genuinely down when
    // the schedule fires below, so `route_end` (inside `fire_one`) answers
    // `Buffered`, never `Delivered`.
    let (tx, rx) = tokio::sync::mpsc::channel(16);
    registry.attach(
        channel.clone(),
        test_features(),
        tx,
        "test-hash".to_string(),
    );
    registry.disconnect(&channel);
    drop(rx);

    let sink: Arc<dyn OutboundSink> = Arc::new(kubeclaw_coordinator::RegistryOutboundSink::new(
        registry.clone(),
    ));
    let mut deps = test_deps(pool.clone());
    deps.outbound = sink;

    let now = chrono::Utc::now();
    let first = fire_at(&deps, schedule_id, now + chrono::Duration::seconds(5)).await;
    assert_eq!(first, FireOutcome::Ran);
    assert!(
        pending_delivery(&pool, schedule_id).await,
        "an undelivered (disconnected) result must leave pending_delivery set"
    );

    // Reconnect: a fresh sender for the same instance_id. `attach`'s drain
    // loop redelivers the buffered OutboundEnd and, per Fix A, fires the
    // hook registered above.
    let (tx2, mut rx2) = tokio::sync::mpsc::channel(16);
    registry.attach(
        channel.clone(),
        test_features(),
        tx2,
        "test-hash".to_string(),
    );

    // Positive control: the reconnected channel really did receive the
    // buffered OutboundEnd -- not just a fake claiming it did.
    let mut saw_end = false;
    while let Ok(msg) = rx2.try_recv() {
        if let Some(kubeclaw_proto::channel::coordinator_msg::Payload::OutboundEnd(_)) =
            msg.unwrap().payload
        {
            saw_end = true;
        }
    }
    assert!(
        saw_end,
        "the reconnected channel must actually receive the buffered OutboundEnd"
    );

    // The hook runs on a spawned task, not inline inside `attach` (a
    // synchronous, lock-holding call) -- give it a bounded number of
    // chances to run before concluding it never cleared the flag.
    let mut cleared = false;
    for _ in 0..50 {
        if !pending_delivery(&pool, schedule_id).await {
            cleared = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        cleared,
        "a result genuinely redelivered on reconnect must clear pending_delivery, \
         not leave the schedule wedged forever (Fix A)"
    );

    // Fix A's whole point: the schedule can fire again now that its prior
    // result has genuinely reached the channel, via redelivery rather than
    // immediate delivery.
    let second = fire_at(&deps, schedule_id, now + chrono::Duration::seconds(30)).await;
    assert_eq!(
        second,
        FireOutcome::Ran,
        "once the buffered result was genuinely redelivered, the schedule must be able to fire again"
    );
}

#[tokio::test]
async fn deny_case_revoked_grant() {
    let pool = test_pool().await;
    let principal = insert_user(&pool, &format!("user-{}", Uuid::new_v4())).await;
    let channel = format!("channel-{}", Uuid::new_v4());
    insert_channel(&pool, &channel).await;
    load_or_create_conversation(&pool, &channel, "watch-conv")
        .await
        .expect("load_or_create_conversation");
    let schedule_id = create_schedule(
        &pool,
        principal,
        &channel,
        "watch-conv",
        "check the fare",
        kubeclaw_store::schedule::Trigger::OneShot(chrono::Utc::now()),
    )
    .await
    .expect("create_schedule");
    // Deliberately no grant at all for this principal: this is the "grant
    // was revoked" case (indistinguishable, from `authorize()`'s point of
    // view, from a grant that was never given -- both are "no matching
    // role_permission row today", which is exactly the point: fire-time
    // authorization checks CURRENT state, not a snapshot from creation time).
    let resource = schedule_resource(schedule_id);
    grant_role(&pool, "channel_instance", &channel, "invoke", &resource).await;
    let deps = test_deps(pool.clone());

    let outcome = fire_now(&deps, schedule_id).await;
    assert!(matches!(outcome, FireOutcome::Denied(_)));
    assert!(deny_audit_row_exists(&pool, principal, &resource).await);
    assert!(schedule_failed_reason(&pool, schedule_id).await.is_some());
}

#[tokio::test]
async fn deny_case_narrowed_channel_ceiling() {
    let pool = test_pool().await;
    let (principal, channel, schedule_id) = due_schedule_fixture(&pool).await;
    // Narrow the channel's ceiling out from under the already-granted
    // principal: delete the channel_instance's role_binding rows without
    // touching the principal's own grant.
    sqlx::query(
        "DELETE FROM role_binding WHERE subject_kind = 'channel_instance' AND subject_id = $1",
    )
    .bind(&channel)
    .execute(&pool)
    .await
    .expect("narrow the ceiling");
    let deps = test_deps(pool.clone());

    let outcome = fire_now(&deps, schedule_id).await;
    assert!(matches!(outcome, FireOutcome::Denied(_)));
    let resource = schedule_resource(schedule_id);
    assert!(deny_audit_row_exists(&pool, principal, &resource).await);
    assert!(schedule_failed_reason(&pool, schedule_id).await.is_some());
}

#[tokio::test]
async fn deny_case_deactivated_principal() {
    let pool = test_pool().await;
    let (principal, _channel, schedule_id) = due_schedule_fixture(&pool).await;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(principal.0)
        .execute(&pool)
        .await
        .expect("deactivate principal");
    let deps = test_deps(pool.clone());

    let outcome = fire_now(&deps, schedule_id).await;
    assert!(matches!(outcome, FireOutcome::Denied(_)));
    let resource = schedule_resource(schedule_id);
    assert!(deny_audit_row_exists(&pool, principal, &resource).await);
    assert!(schedule_failed_reason(&pool, schedule_id).await.is_some());
}

#[tokio::test]
async fn deny_case_deleted_channel_instance() {
    let pool = test_pool().await;
    let (principal, channel, schedule_id) = due_schedule_fixture(&pool).await;
    // Delete the channel_instance row itself, leaving its role_binding
    // ceiling rows in place. This is deliberate: role_binding.subject_id has
    // no foreign key to channel_instance (crates/store/migrations/0002_rbac.sql),
    // so the stale grant would make `authorize()` alone say Allow. This test
    // exists specifically to catch a regression where the explicit
    // channel-existence check in `fire_one` is removed as "redundant" with
    // `authorize()` -- it is not redundant, and this is the proof.
    //
    // A plain `DELETE FROM channel_instance` is enough to reach this state:
    // `schedule.channel_instance_id` used to be `REFERENCES
    // channel_instance(id) ON DELETE CASCADE` (0006_schedule.sql), which
    // would have cascade-deleted this very schedule row -- silently, with
    // no audit row, before `fire_one` ever ran, and before this test's own
    // `fire_now` call. 0008_schedule_channel_fk_no_cascade.sql drops that FK
    // entirely (mirroring role_binding.subject_id's own no-FK precedent), so
    // the schedule row now survives its channel instance and this test
    // exercises the real production deletion path, not a
    // session_replication_role-manufactured stand-in for it.
    sqlx::query("DELETE FROM channel_instance WHERE id = $1")
        .bind(&channel)
        .execute(&pool)
        .await
        .expect("delete channel_instance");
    let deps = test_deps(pool.clone());

    let outcome = fire_now(&deps, schedule_id).await;
    assert!(matches!(outcome, FireOutcome::Denied(_)));
    let resource = schedule_resource(schedule_id);
    assert!(deny_audit_row_exists(&pool, principal, &resource).await);
    assert!(schedule_failed_reason(&pool, schedule_id).await.is_some());
}

#[tokio::test]
async fn deny_case_deleted_conversation_never_silently_recreated() {
    let pool = test_pool().await;
    let (principal, channel, schedule_id) = due_schedule_fixture(&pool).await;
    // Delete the conversation the schedule points at. If `fire_one` used
    // `load_or_create_conversation` instead of `load_conversation`, this
    // would silently succeed with a brand-new, history-free conversation --
    // exactly the "premise lost" failure M2a spec §6.2 calls out. Deleting
    // by (channel_instance, conversation_ref) rather than guessing an id
    // column keeps this test independent of the conversation table's
    // primary-key shape.
    sqlx::query(
        "DELETE FROM conversation WHERE channel_instance_id = $1 AND conversation_ref = $2",
    )
    .bind(&channel)
    .bind("watch-conv")
    .execute(&pool)
    .await
    .expect("delete conversation");
    let deps = test_deps(pool.clone());

    let outcome = fire_now(&deps, schedule_id).await;
    assert!(matches!(outcome, FireOutcome::Denied(_)));
    let resource = schedule_resource(schedule_id);
    assert!(deny_audit_row_exists(&pool, principal, &resource).await);
    assert!(schedule_failed_reason(&pool, schedule_id).await.is_some());

    // The positive control for "never silently recreated": no new
    // conversation exists for this (channel_instance, conversation_ref)
    // pair after the denied fire attempt.
    let recreated: Option<uuid::Uuid> = sqlx::query_scalar(
        "SELECT id FROM conversation WHERE channel_instance_id = $1 AND conversation_ref = $2",
    )
    .bind(&channel)
    .bind("watch-conv")
    .fetch_optional(&pool)
    .await
    .expect("query conversation");
    assert!(
        recreated.is_none(),
        "a denied fire must never recreate the conversation it was denied for"
    );
}

/// Review fix 1: quota must gate schedule FIRING too. Two due schedules for
/// the same principal, distinct `next_fire_at` so `due_schedules`' `ORDER
/// BY next_fire_at ASC` makes processing order deterministic, and a
/// principal bucket with capacity 1: the first firing is the positive
/// control (it must run while a token remains), the second must be denied
/// -- audited and marked failed, per §6.2's "never a silent drop", exactly
/// like the other deny cases -- not silently dropped and not silently
/// suppressed (suppression is `pending_delivery`-only, which this schedule
/// never sets).
#[tokio::test]
async fn schedule_fire_is_denied_once_quota_is_exhausted_with_a_positive_control() {
    let pool = test_pool().await;
    let principal = insert_user(&pool, &format!("user-{}", Uuid::new_v4())).await;
    let channel = format!("channel-{}", Uuid::new_v4());
    insert_channel(&pool, &channel).await;
    load_or_create_conversation(&pool, &channel, "watch-conv-1")
        .await
        .expect("load_or_create_conversation 1");
    load_or_create_conversation(&pool, &channel, "watch-conv-2")
        .await
        .expect("load_or_create_conversation 2");

    let now = chrono::Utc::now();
    let schedule_1 = create_schedule(
        &pool,
        principal,
        &channel,
        "watch-conv-1",
        "first",
        kubeclaw_store::schedule::Trigger::OneShot(now),
    )
    .await
    .expect("create_schedule 1");
    let schedule_2 = create_schedule(
        &pool,
        principal,
        &channel,
        "watch-conv-2",
        "second",
        kubeclaw_store::schedule::Trigger::OneShot(now + chrono::Duration::milliseconds(1)),
    )
    .await
    .expect("create_schedule 2");

    for id in [schedule_1, schedule_2] {
        let resource = schedule_resource(id);
        grant_role(&pool, "user", &principal.0.to_string(), "invoke", &resource).await;
        grant_role(&pool, "channel_instance", &channel, "invoke", &resource).await;
    }

    // Capacity 1, zero refill: exactly one schedule_fire call is allowed.
    insert_principal_bucket(&pool, principal.0, "schedule_fire", 1.0).await;
    let deps = test_deps(pool.clone());

    let results = fire_due_schedules(&deps, now + chrono::Duration::seconds(1))
        .await
        .expect("fire_due_schedules");
    let outcome_1 = results
        .iter()
        .find(|(id, _)| *id == schedule_1)
        .map(|(_, outcome)| outcome.clone())
        .expect("schedule_1 must be due");
    let outcome_2 = results
        .iter()
        .find(|(id, _)| *id == schedule_2)
        .map(|(_, outcome)| outcome.clone())
        .expect("schedule_2 must be due");

    assert_eq!(
        outcome_1,
        FireOutcome::Ran,
        "positive control: the first firing must run while the bucket still has a token"
    );
    assert!(
        matches!(outcome_2, FireOutcome::Denied(_)),
        "the second firing must be denied once schedule_fire quota is exhausted, got {outcome_2:?}"
    );

    let resource_2 = schedule_resource(schedule_2);
    assert!(
        deny_audit_row_exists(&pool, principal, &resource_2).await,
        "a quota-denied firing must write an audit row like every other deny case"
    );
    assert!(
        schedule_failed_reason(&pool, schedule_2).await.is_some(),
        "a quota-denied firing must mark the schedule failed, never a silent drop"
    );
}

/// Task 10 fix 1 (regression): `fire_due_schedules` used to propagate
/// `fire_one`'s `Err` with `?`, aborting the whole poll. `due_schedules`
/// orders by `next_fire_at ASC`, so a schedule that fails BEFORE
/// `advance_next_fire_at` has run for it stays first in the queue on every
/// subsequent poll too -- with the old `?`, every schedule ordered after it
/// would never get an attempt, forever (the exact "scheduler wedged
/// permanently" bug this task already fixed once by a different route).
///
/// The bad row is a `cron` schedule inserted directly via `sqlx::query`,
/// bypassing `create_schedule`'s validation (which would reject this cron
/// expression outright) -- the only way to get an invalid `cron_expr` into
/// the table at all. It reaches `authorize()` (granted, same as the good
/// schedule) and only then fails, inside `advance_next_fire_at`'s
/// `next_cron_occurrence` call.
#[tokio::test]
async fn one_bad_schedule_does_not_abort_the_rest_of_the_batch() {
    let pool = test_pool().await;

    let poll_now = chrono::Utc::now();
    let bad_next_fire_at = poll_now - chrono::Duration::seconds(60);
    let good_next_fire_at = poll_now - chrono::Duration::seconds(30);

    let (principal, channel, good_id) = due_schedule_fixture_with(
        &pool,
        kubeclaw_store::schedule::Trigger::OneShot(good_next_fire_at),
    )
    .await;

    let bad_row_id: Uuid = sqlx::query_scalar(
        r#"
        INSERT INTO schedule
            (principal, channel_instance_id, conversation_ref, payload, trigger_kind, cron_expr, run_at, next_fire_at)
        VALUES ($1, $2, 'watch-conv', 'bad payload', 'cron', $3, NULL, $4)
        RETURNING id
        "#,
    )
    .bind(principal.0)
    .bind(&channel)
    .bind("not a valid cron expression")
    .bind(bad_next_fire_at)
    .fetch_one(&pool)
    .await
    .expect("insert an invalid-cron schedule row directly, bypassing create_schedule");
    let bad_id = kubeclaw_store::schedule::ScheduleId(bad_row_id);

    let bad_resource = schedule_resource(bad_id);
    grant_role(
        &pool,
        "user",
        &principal.0.to_string(),
        "invoke",
        &bad_resource,
    )
    .await;
    grant_role(&pool, "channel_instance", &channel, "invoke", &bad_resource).await;

    // Make the ordering assumption explicit and verify it holds, rather
    // than trusting the chosen timestamps blindly: if the bad row sorted
    // SECOND, this test would pass even against the unfixed `?`-based
    // code, because the good row's outcome would already have been pushed
    // to `results` before the bad row's error ever aborted the loop.
    let due = kubeclaw_store::schedule::due_schedules(&pool, poll_now)
        .await
        .expect("due_schedules");
    assert_eq!(
        due.iter().map(|r| r.id).collect::<Vec<_>>(),
        vec![bad_id, good_id],
        "the bad schedule must sort before the good one for this test to prove anything"
    );

    let deps = test_deps(pool.clone());
    let results = fire_due_schedules(&deps, poll_now)
        .await
        .expect("fire_due_schedules must not abort the whole batch over one bad row");

    assert!(
        results.iter().all(|(id, _)| *id != bad_id),
        "the bad schedule produced no outcome (Task 10 decision: no new FireOutcome variant, \
         just absent from the Vec), but got {results:?}"
    );
    assert_eq!(
        results
            .iter()
            .find(|(id, _)| *id == good_id)
            .map(|(_, outcome)| outcome.clone()),
        Some(FireOutcome::Ran),
        "the good schedule, ordered strictly after the bad one, must still have run: {results:?}"
    );
}

/// Review fix 3: `kubeclaw/schedule_turn` must be reachable through the
/// same `BuiltinTool` seam (`TurnDeps.builtins`) every other coordinator
/// built-in uses, not just callable as a free function nothing wires up.
/// Positive-and-negative pair on the SAME builtins list and SAME policy
/// state, differing only in which principal is asked about, so this cannot
/// pass against an implementation that always shows (or always hides) the
/// tool regardless of authorization.
#[tokio::test]
async fn schedule_turn_builtin_is_visible_only_to_an_authorized_principal() {
    let pool = test_pool().await;
    let authorized = insert_user(&pool, "authorized").await;
    let unauthorized = insert_user(&pool, "unauthorized").await;
    insert_channel(&pool, "builtin-channel").await;
    let conversation = load_or_create_conversation(&pool, "builtin-channel", "builtin-conv")
        .await
        .expect("load_or_create_conversation");

    let resource = format!(
        "tool:{}",
        kubeclaw_coordinator::schedule::SCHEDULE_TURN_TOOL
    );
    grant_role(
        &pool,
        "user",
        &authorized.0.to_string(),
        "invoke",
        &resource,
    )
    .await;
    // The channel's own ceiling must also permit it -- effective access is
    // grants ∩ ceiling, never the user grant alone (architecture §7 step 6).
    grant_role(
        &pool,
        "channel_instance",
        "builtin-channel",
        "invoke",
        &resource,
    )
    .await;

    let policy = SqlPolicyEngine::new(pool.clone());
    let builtins: Vec<Arc<dyn kubeclaw_coordinator::turn::tools::BuiltinTool>> = vec![Arc::new(
        kubeclaw_coordinator::schedule::ScheduleTurnBuiltin::new(pool.clone()),
    )];

    let authorized_ctx = TurnContext {
        conversation,
        principal: authorized,
        channel_instance: "builtin-channel".to_string(),
        conversation_ref: "builtin-conv".to_string(),
        turn_id: TurnId("turn-authorized".to_string()),
    };
    let no_capabilities = kubeclaw_coordinator::FakeCapability::new(vec![], HashMap::new());
    let visible = kubeclaw_coordinator::turn::tools::visible_tool_list(
        &pool,
        &policy,
        &authorized_ctx,
        &builtins,
        &no_capabilities,
        None,
        std::time::Duration::from_secs(60),
    )
    .await
    .expect("visible_tool_list for authorized principal");
    assert!(
        visible
            .iter()
            .any(|t| t.name == kubeclaw_coordinator::schedule::SCHEDULE_TURN_TOOL),
        "schedule_turn must be visible to an authorized principal"
    );

    let unauthorized_ctx = TurnContext {
        conversation,
        principal: unauthorized,
        channel_instance: "builtin-channel".to_string(),
        conversation_ref: "builtin-conv".to_string(),
        turn_id: TurnId("turn-unauthorized".to_string()),
    };
    let visible = kubeclaw_coordinator::turn::tools::visible_tool_list(
        &pool,
        &policy,
        &unauthorized_ctx,
        &builtins,
        &no_capabilities,
        None,
        std::time::Duration::from_secs(60),
    )
    .await
    .expect("visible_tool_list for unauthorized principal");
    assert!(
        !visible
            .iter()
            .any(|t| t.name == kubeclaw_coordinator::schedule::SCHEDULE_TURN_TOOL),
        "schedule_turn must be invisible to an unauthorized (never-granted) principal"
    );
}

/// An `LlmProvider` that panics instead of answering. Same shape as
/// `channel_service.rs`'s `PanickingLlm` -- the only way to drive a real
/// panic through `fire_one` -> `run_turn` without an actual bug in
/// `run_turn`'s own call graph -- duplicated rather than imported because
/// each file under `tests/` compiles as its own crate and this repo has no
/// shared `tests/support` module for the two to import a common type from.
struct PanickingLlm;

#[async_trait::async_trait]
impl LlmProvider for PanickingLlm {
    async fn complete(&self, _req: CompletionRequest) -> anyhow::Result<CompletionStream> {
        panic!("PanickingLlm: injected panic for run_scheduler's panic-recovery regression test");
    }
}

/// A `tracing_subscriber::fmt::MakeWriter` that captures formatted log
/// lines into a shared buffer instead of stdout. Used only by the
/// regression test below, so it can assert on the exact "PANIC in
/// scheduler tick" line rather than on timing alone -- the loop merely not
/// having reached a second tick yet would look identical to a real
/// recovery if all this test checked was `!handle.is_finished()`.
#[derive(Clone, Default)]
struct CapturingWriter(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for CapturingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturingWriter {
    type Writer = CapturingWriter;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// Task 10 fix-round-2 regression test for the highest-consequence of the
/// three Task 10 panic-recovery sites: `run_scheduler`'s `catch_unwind`
/// wrapping each poll tick. Before that fix, a panic mid-tick would unwind
/// straight through the `tokio::spawn`ed task with no `JoinHandle` kept by
/// `run_server`, silently ending scheduling for the rest of the process's
/// life while the gRPC port stayed up reporting healthy -- every schedule
/// in the deployment dead with nothing saying so.
///
/// `run_scheduler` moved from the `kubeclaw-coordinator` binary into this
/// library crate (see its doc comment in `src/schedule/mod.rs`) precisely
/// so this test, living in `tests/` and therefore only able to see the
/// library crate's public API, could call it directly -- a `src/bin/`
/// binary's private functions are otherwise unreachable from here.
///
/// Reuses `due_schedule_fixture` and `test_deps` from the rest of this
/// file, swapping in `PanickingLlm` for `llm` -- the same fixtures every
/// other `fire_one`/`fire_due_schedules` test in this file already uses.
#[tokio::test]
async fn run_scheduler_survives_a_panicking_tick_and_keeps_polling() {
    let log_buf = Arc::new(std::sync::Mutex::new(Vec::new()));
    let subscriber = tracing_subscriber::fmt()
        .with_writer(CapturingWriter(log_buf.clone()))
        .with_ansi(false)
        .finish();
    let _tracing_guard = tracing::subscriber::set_default(subscriber);

    let pool = test_pool().await;
    let (_principal, _channel, _schedule_id) = due_schedule_fixture(&pool).await;
    let mut deps = test_deps(pool.clone());
    deps.llm = Arc::new(PanickingLlm);
    let deps = Arc::new(deps);

    let handle = tokio::spawn(run_scheduler(deps));

    // `SCHEDULE_POLL_INTERVAL` is 5s and `run_scheduler`'s
    // `tokio::time::interval` runs on the real clock (nothing to
    // fast-forward with a paused-time runtime here) -- 7s comfortably
    // clears one full tick plus the panicking turn and the log write.
    tokio::time::sleep(std::time::Duration::from_secs(7)).await;

    assert!(
        !handle.is_finished(),
        "run_scheduler must still be running after a panicking tick -- a panic that escaped \
         its catch_unwind would permanently kill scheduling while the gRPC port stayed up"
    );

    let log = String::from_utf8(log_buf.lock().unwrap().clone()).expect("utf8 log output");
    assert!(
        log.contains("PANIC in scheduler tick"),
        "the recovered panic must be logged as the operational emergency it is; got: {log}"
    );

    handle.abort();
}

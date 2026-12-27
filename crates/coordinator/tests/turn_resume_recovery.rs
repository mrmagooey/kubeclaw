//! Turn resume, recovery layer (docs/specs/2026-12-01-v2-turn-resume.md sections 7 to 9, 11, 12; plan task T2). Real Postgres. A "dead owner"
//! is a random instance id: its rows are seeded through the store, and a second process identity (a `TurnDeps` with its own
//! `BackgroundJobs` instance id, registry and sink) runs `recover_startup` on the same database.
//!
//! The resumed body itself (turn resume T3) is covered in `turn_resume.rs`; here a taken-over row only has to reach it. These tests check
//! what T2 guarantees: the takeover (owner, `resume_count`), the slot reserved before the gate fires, the labels of the rows that are not
//! resumed, the gating and the shutdown flag. A resumable row whose model script is empty now ends `failed` instead of `interrupted`,
//! which these tests do not depend on.
//!
//! The metric counters are process-global: every test that runs a startup pass holds `METRICS` for its whole run and waits for its rows to
//! settle, so its deltas are its own.

mod common;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use kubeclaw_coordinator::llm::{
    CompletionRequest, CompletionStream, FakeLlm, LlmProvider, StreamEvent,
};
use kubeclaw_coordinator::replica::{open_instance_session, InstanceLockHeld};
use kubeclaw_coordinator::turn::claim_gate::{ReplicaVersion, VersionGate};
use kubeclaw_coordinator::turn::control::SlotKey;
use kubeclaw_coordinator::turn::dead_owner::{ClaimPreference, LockProbe, PgLockProbe};
use kubeclaw_coordinator::turn::durable::{
    inbound_row, running_row, InboundTurnPayload, Phase1Gate, TurnRowGuard,
};
use kubeclaw_coordinator::turn::metrics::resumes_total;
use kubeclaw_coordinator::turn::recovery::{
    recover_claims, recover_pass, recover_startup, ClaimPolicy, Recovery, RecoveryCounts,
};
use kubeclaw_coordinator::turn::TurnDeps;
use kubeclaw_coordinator::{ConnectionRegistry, FakeJobRunner, RegistryOutboundSink};
use kubeclaw_store::conversation::{claim_or_load, Claimed, ConversationId};
use kubeclaw_store::coordinator_instance::{self as ci, NewInstance};
use kubeclaw_store::turn::{
    self as turn_store, EndReason, ResumePatch, ResumePhase, ResumeRecord, TurnKind, TurnRow,
    TurnState,
};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

static METRICS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const CRED: &str = "cred";

async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db().await
}

// ---------- fixtures ----------

async fn insert_instance(pool: &PgPool, id: &str, verification: &str) {
    let ty = format!("{id}-type");
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features) \
         VALUES ($1, $2, 'brokered', $3, '{}'::jsonb)",
    )
    .bind(&ty)
    .bind(format!("registry.example/chan@sha256:{}", "0".repeat(64)))
    .bind(verification)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO channel_instance (id, type, config, credential_ref) VALUES ($1, $2, '{}'::jsonb, $3)")
        .bind(id)
        .bind(&ty)
        .bind(kubeclaw_store::registry::hash_credential(CRED))
        .execute(pool)
        .await
        .unwrap();
}

async fn insert_active_user(pool: &PgPool) -> Uuid {
    let user_id = Uuid::new_v4();
    sqlx::query(r#"INSERT INTO "user" (id, username, status) VALUES ($1, $2, 'active')"#)
        .bind(user_id)
        .bind(format!("user-{user_id}"))
        .execute(pool)
        .await
        .unwrap();
    user_id
}

async fn conversation_of(
    pool: &PgPool,
    instance: &str,
    conv_ref: &str,
    user: Uuid,
) -> ConversationId {
    match claim_or_load(pool, instance, conv_ref, user, true)
        .await
        .unwrap()
    {
        Claimed::Owned(row) => row.id,
        other => panic!("{other:?}"),
    }
}

struct Proc {
    pool: PgPool,
    deps: Arc<TurnDeps>,
    registry: Arc<ConnectionRegistry>,
    sink: Arc<RegistryOutboundSink>,
}

fn process_with_llm(pool: &PgPool, llm: Arc<dyn LlmProvider>) -> Proc {
    let registry = Arc::new(ConnectionRegistry::new());
    let sink = Arc::new(RegistryOutboundSink::new(registry.clone()));
    sink.set_pool(pool.clone());
    let deps = Arc::new(TurnDeps {
        outbound: sink.clone(),
        llm,
        jobs: Arc::new(FakeJobRunner::new(HashMap::new())),
        ..common::test_deps(pool.clone())
    });
    Proc {
        pool: pool.clone(),
        deps,
        registry,
        sink,
    }
}

fn process(pool: &PgPool) -> Proc {
    process_with_llm(pool, Arc::new(FakeLlm::scripted(vec![])))
}

impl Proc {
    fn recovery(&self, max_resumes: u32, resume_max_age_secs: u64) -> Recovery {
        Recovery::new(
            self.deps.clone(),
            self.sink.clone(),
            Duration::from_secs(900),
        )
        .with_resume(max_resumes, Duration::from_secs(resume_max_age_secs))
    }

    fn id(&self) -> Uuid {
        self.deps.background.instance_id()
    }

    /// Runs the startup pass to the end of its phase 1 + 2 (the call returns when both have been started).
    async fn startup(&self, max_resumes: u32) -> RecoveryCounts {
        let gate = Phase1Gate::new();
        recover_startup(&self.recovery(max_resumes, 3600), gate.signal())
            .await
            .unwrap()
    }
}

/// Makes the row look abandoned by `owner`: its lease ends `lease_in_secs` from now (negative = lapsed).
async fn abandon(pool: &PgPool, id: Uuid, owner: Uuid, lease_in_secs: i64) {
    sqlx::query("UPDATE turn SET owner_instance = $2, lease_until = now() + make_interval(secs => $3::float8) WHERE id = $1")
        .bind(id)
        .bind(owner)
        .bind(lease_in_secs as f64)
        .execute(pool)
        .await
        .unwrap();
}

async fn row(pool: &PgPool, id: Uuid) -> TurnRow {
    turn_store::get(pool, id)
        .await
        .unwrap()
        .expect("row exists")
}

async fn until_row(pool: &PgPool, id: Uuid, what: &str, ok: impl Fn(&TurnRow) -> bool) -> TurnRow {
    let mut last = None;
    for _ in 0..500 {
        let r = row(pool, id).await;
        if ok(&r) {
            return r;
        }
        last = Some(r);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("turn row {id} never reached: {what}; last: {last:?}");
}

async fn until_ended(pool: &PgPool, id: Uuid) -> TurnRow {
    until_row(pool, id, "ended", |r| r.state == TurnState::Ended).await
}

async fn user_message(pool: &PgPool, conv: ConversationId, text: &str) -> i64 {
    kubeclaw_store::conversation::append_message(
        pool,
        conv,
        "user",
        &json!([{"type": "text", "text": text}]),
        None,
    )
    .await
    .unwrap()
}

fn inbound_patch(input: i64, weak_sender: Option<&str>, kind: i32) -> ResumePatch {
    ResumePatch {
        phase: Some(ResumePhase::Input),
        input_last_id: Some(input),
        user_message_id: Some(input),
        direct: Some(false),
        conversation_kind: Some(kind),
        native_identity: Some("alice-native".into()),
        weak_sender: weak_sender.map(str::to_string),
        ..Default::default()
    }
}

/// A `running` inbound row of a dead owner whose input is committed: the user row exists, the payload is gone, the record is written.
async fn seed_inbound(
    pool: &PgPool,
    instance: &str,
    conv_ref: &str,
    user: Uuid,
    patch_for: impl FnOnce(i64) -> ResumePatch,
) -> (Uuid, ConversationId, i64) {
    let conv = conversation_of(pool, instance, conv_ref, user).await;
    let input = user_message(pool, conv, "do the thing").await;
    let id = Uuid::new_v4();
    let dead = Uuid::new_v4();
    let payload = InboundTurnPayload {
        owner_principal: user,
        owner_anon_subject: None,
        principal: user,
        idem: None,
        text: "gone".into(),
        attachments: vec![],
        weak_sender: None,
        direct: false,
        native_identity: "alice-native".into(),
        conversation_kind: 0,
        native_message_id: "native-1".into(),
        claim: true,
        verified_hash: "h".into(),
    };
    let new = inbound_row(dead, id, instance, conv_ref, user, &payload);
    let mut tx = pool.begin().await.unwrap();
    turn_store::admit_inbound_turn(&mut tx, instance, None, &new, true)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    turn_store::null_payload(pool, &kubeclaw_store::fence::Fence::fresh(id, dead))
        .await
        .unwrap();
    turn_store::set_conversation_id(pool, &kubeclaw_store::fence::Fence::fresh(id, dead), conv.0)
        .await
        .unwrap();
    assert!(turn_store::merge_resume(
        pool,
        &kubeclaw_store::fence::Fence::fresh(id, dead),
        &patch_for(input)
    )
    .await
    .unwrap());
    abandon(pool, id, dead, -10).await;
    (id, conv, input)
}

/// A plain resumable inbound row on a fresh conversation of `instance`.
async fn seed_plain_inbound(pool: &PgPool, instance: &str, conv_ref: &str, user: Uuid) -> Uuid {
    seed_inbound(pool, instance, conv_ref, user, |i| {
        inbound_patch(i, None, 0)
    })
    .await
    .0
}

#[allow(clippy::too_many_arguments)]
async fn seed_running_row(
    pool: &PgPool,
    kind: TurnKind,
    instance: &str,
    conv_ref: &str,
    user: Uuid,
    conv: ConversationId,
    source_ref: String,
    record: Option<ResumeRecord>,
) -> Uuid {
    let id = Uuid::new_v4();
    let dead = Uuid::new_v4();
    // One running row per conversation key (migration 0114): a further seeded row of a key that already has one gets a key of its own
    // (the row names its conversation by id, so recovery does not read the ref).
    let taken: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM turn WHERE channel_instance_id = $1 AND conversation_ref = $2 AND state = 'running')",
    )
    .bind(instance)
    .bind(conv_ref)
    .fetch_one(pool)
    .await
    .unwrap();
    let conv_ref = if taken {
        format!("{conv_ref}-{id}")
    } else {
        conv_ref.to_string()
    };
    let mut new = running_row(
        dead, kind, id, instance, &conv_ref, user, conv.0, source_ref,
    );
    new.resume = record;
    let mut conn = pool.acquire().await.unwrap();
    turn_store::insert_running(&mut conn, &new).await.unwrap();
    drop(conn);
    abandon(pool, id, dead, -10).await;
    id
}

/// What a row must look like after a takeover, whatever T3's body then did with it.
async fn assert_taken_over(p: &Proc, id: Uuid) {
    let r = row(&p.pool, id).await;
    assert_eq!(r.resume_count, 1, "{r:?}");
    assert_eq!(r.owner_instance, p.id(), "{r:?}");
}

async fn assert_interrupted_not_resumed(p: &Proc, id: Uuid) {
    let r = until_ended(&p.pool, id).await;
    // `resume_count` is unchanged by a row that is not taken over (a row seeded as exhausted keeps its 3).
    assert_eq!(r.end_reason, Some(EndReason::Interrupted), "{r:?}");
    assert!(r.resume_count == 0 || r.resume_count == 3, "{r:?}");
    assert_eq!(
        r.owner_instance,
        p.id(),
        "recovery takes a row over (a new execution) before it ends it, resumed or not: {r:?}"
    );
}

/// A schedule fixture (principal, instance, schedule) plus the conversation, due now.
async fn schedule_world(
    pool: &PgPool,
) -> (
    kubeclaw_store::PrincipalId,
    String,
    kubeclaw_store::schedule::ScheduleId,
    ConversationId,
) {
    let (principal, channel, schedule) = common::due_schedule_fixture(pool).await;
    let conv = kubeclaw_store::conversation::load_conversation(pool, &channel, common::WATCH_CONV)
        .await
        .unwrap()
        .unwrap();
    (principal, channel, schedule, conv)
}

async fn set_last_turn(pool: &PgPool, schedule: kubeclaw_store::schedule::ScheduleId, turn: Uuid) {
    sqlx::query("UPDATE schedule SET last_turn_id = $2, pending_delivery = true WHERE id = $1")
        .bind(schedule.0)
        .bind(turn.to_string())
        .execute(pool)
        .await
        .unwrap();
}

// ---------- dead-owner recovery (HA R3) ----------

async fn register_row(pool: &PgPool, id: Uuid) {
    ci::register(
        pool,
        &NewInstance {
            id,
            pod_name: "p".into(),
            pod_ip: "10.0.0.1".into(),
            gateway_port: 1,
            admin_port: 2,
            grpc_port: 3,
            tls: false,
            binary_version: "0.1.0".into(),
            schema_version: 110,
            mode: "single".into(),
        },
    )
    .await
    .unwrap();
}

/// A peer that is alive in both senses: a fresh instance row and its instance lock held on a session of its own.
struct Peer {
    id: Uuid,
    _held: InstanceLockHeld,
}

async fn live_peer(pool: &PgPool, url: &str) -> Peer {
    let id = Uuid::new_v4();
    let held = open_instance_session(url, id)
        .await
        .unwrap()
        .take()
        .await
        .unwrap();
    register_row(pool, id).await;
    Peer { id, _held: held }
}

fn with_probe(rec: Recovery, url: &str) -> Recovery {
    rec.with_claims(ClaimPolicy {
        probe: Arc::new(PgLockProbe::new(url)),
        ..ClaimPolicy::local()
    })
}

/// A queued inbound row of a dead owner, admitted `age_secs` ago.
async fn seed_queued(
    pool: &PgPool,
    instance: &str,
    conv_ref: &str,
    user: Uuid,
    age_secs: i64,
) -> Uuid {
    let id = Uuid::new_v4();
    let dead = Uuid::new_v4();
    let payload = InboundTurnPayload {
        owner_principal: user,
        owner_anon_subject: None,
        principal: user,
        idem: None,
        text: "queued".into(),
        attachments: vec![],
        weak_sender: None,
        direct: false,
        native_identity: "alice-native".into(),
        conversation_kind: 0,
        native_message_id: format!("native-{id}"),
        claim: true,
        verified_hash: kubeclaw_store::registry::hash_credential(CRED),
    };
    let new = inbound_row(dead, id, instance, conv_ref, user, &payload);
    let mut tx = pool.begin().await.unwrap();
    turn_store::admit_inbound_turn(&mut tx, instance, None, &new, false)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    abandon(pool, id, dead, -10).await;
    sqlx::query(
        "UPDATE turn SET created_at = now() - make_interval(secs => $2::float8) WHERE id = $1",
    )
    .bind(id)
    .bind(age_secs as f64)
    .execute(pool)
    .await
    .unwrap();
    id
}

/// A pending approval of `turn` (or of the agent run `run`) on `instance`, expiring `expires_in_secs` from now.
async fn pending_approval(
    pool: &PgPool,
    instance: &str,
    user: Uuid,
    turn: &str,
    run: Option<Uuid>,
    expires_in_secs: i64,
) -> Uuid {
    let id = Uuid::new_v4();
    kubeclaw_store::approval_request::insert(
        pool,
        &kubeclaw_store::approval_request::NewApproval {
            id,
            principal: user,
            turn_id: turn.into(),
            channel_instance: instance.into(),
            conversation_ref: "room".into(),
            tool: "mail__send".into(),
            source: json!({"kind": "capability", "capability": "mail"}),
            reasons: json!([{"kind": "approval_tools"}]),
            rewritten_by: None,
            arguments_sha256: "ab".repeat(32),
            rationale: None,
            expires_at: chrono::Utc::now() + chrono::Duration::minutes(5),
            required_resources: None,
            channel_code_hash: None,
            owner_subject: None,
        },
    )
    .await
    .unwrap();
    sqlx::query("UPDATE approval_request SET agent_run_id = $2, expires_at = now() + make_interval(secs => $3::float8) WHERE id = $1")
        .bind(id)
        .bind(run)
        .bind(expires_in_secs as f64)
        .execute(pool)
        .await
        .unwrap();
    id
}

async fn approval_state(pool: &PgPool, id: Uuid) -> (String, Option<String>) {
    sqlx::query_as("SELECT state, resolution FROM approval_request WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

fn cancelled_by_restart() -> (String, Option<String>) {
    ("cancelled".into(), Some("coordinator_restart".into()))
}

async fn untouched(pool: &PgPool, id: Uuid, owner: Uuid, execution: i32) {
    let r = row(pool, id).await;
    assert_eq!(
        (
            r.owner_instance,
            r.state != TurnState::Ended,
            r.resume_count,
            r.execution
        ),
        (owner, true, 0, execution),
        "{r:?}"
    );
}

#[tokio::test]
async fn a_live_peers_running_queued_rows_and_pending_approvals_are_never_claimed() {
    let _m = METRICS.lock().await;
    let (pool, g) = test_pool().await;
    insert_instance(&pool, "chan-live", "none").await;
    let user = insert_active_user(&pool).await;
    let peer = live_peer(&pool, g.url()).await;
    let running = seed_plain_inbound(&pool, "chan-live", "c1", user).await;
    let queued = seed_queued(&pool, "chan-live", "c2", user, 0).await;
    for id in [running, queued] {
        abandon(&pool, id, peer.id, 50).await;
    }
    let approval =
        pending_approval(&pool, "chan-live", user, &running.to_string(), None, 300).await;
    let (e_run, e_q) = (
        row(&pool, running).await.execution,
        row(&pool, queued).await.execution,
    );
    let p = process(&pool);
    let rec = with_probe(p.recovery(3, 3600), g.url());
    recover_startup(&rec, Phase1Gate::new().signal())
        .await
        .unwrap();
    recover_pass(&rec).await.unwrap();
    untouched(&pool, running, peer.id, e_run).await;
    untouched(&pool, queued, peer.id, e_q).await;
    assert_eq!(approval_state(&pool, approval).await.0, "pending");
}

#[tokio::test]
async fn an_owner_whose_row_is_stopped_is_recovered_whatever_its_lease() {
    let _m = METRICS.lock().await;
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-stop", "none").await;
    let user = insert_active_user(&pool).await;
    let owner = Uuid::new_v4();
    register_row(&pool, owner).await;
    ci::mark_stopped(&pool, owner).await.unwrap();
    let running = seed_plain_inbound(&pool, "chan-stop", "c1", user).await;
    let queued = seed_queued(&pool, "chan-stop", "c2", user, 0).await;
    for id in [running, queued] {
        abandon(&pool, id, owner, 50).await;
    }
    let approval =
        pending_approval(&pool, "chan-stop", user, &running.to_string(), None, 300).await;
    let (e_run, e_q) = (
        row(&pool, running).await.execution,
        row(&pool, queued).await.execution,
    );
    let p = process(&pool);
    p.startup(3).await;
    let r = row(&pool, running).await;
    assert_eq!(
        (r.owner_instance, r.resume_count, r.execution),
        (p.id(), 1, e_run + 1),
        "{r:?}"
    );
    let q = row(&pool, queued).await;
    assert_eq!((q.owner_instance, q.execution), (p.id(), e_q + 1), "{q:?}");
    assert_eq!(
        approval_state(&pool, approval).await,
        cancelled_by_restart()
    );
}

#[tokio::test]
async fn an_owner_whose_heartbeat_aged_out_is_recovered_before_its_lease_lapses() {
    let _m = METRICS.lock().await;
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-aged", "none").await;
    let user = insert_active_user(&pool).await;
    let owner = Uuid::new_v4();
    register_row(&pool, owner).await;
    sqlx::query("UPDATE coordinator_instance SET last_seen_at = now() - interval '16 seconds' WHERE id = $1")
        .bind(owner)
        .execute(&pool)
        .await
        .unwrap();
    let id = seed_plain_inbound(&pool, "chan-aged", "c1", user).await;
    abandon(&pool, id, owner, 40).await;
    let p = process(&pool);
    p.startup(3).await;
    assert_taken_over(&p, id).await;
}

#[tokio::test]
async fn an_owner_with_a_live_row_but_a_takeable_lock_is_recovered_at_once() {
    let _m = METRICS.lock().await;
    let (pool, g) = test_pool().await;
    insert_instance(&pool, "chan-lock", "none").await;
    let user = insert_active_user(&pool).await;
    // The process died a moment ago: its row still reads alive, but nobody holds its instance lock.
    let owner = Uuid::new_v4();
    register_row(&pool, owner).await;
    let id = seed_plain_inbound(&pool, "chan-lock", "c1", user).await;
    abandon(&pool, id, owner, 50).await;
    let p = process(&pool);
    // Without the probe the live-looking row protects it (the default `NoProbe`).
    recover_pass(&p.recovery(3, 3600)).await.unwrap();
    untouched(&pool, id, owner, row(&pool, id).await.execution).await;
    let rec = with_probe(p.recovery(3, 3600), g.url());
    recover_startup(&rec, Phase1Gate::new().signal())
        .await
        .unwrap();
    assert_taken_over(&p, id).await;
}

#[tokio::test]
async fn an_owner_that_holds_its_lock_is_left_alone_until_its_lease_lapses() {
    let _m = METRICS.lock().await;
    let (pool, g) = test_pool().await;
    insert_instance(&pool, "chan-held", "none").await;
    let user = insert_active_user(&pool).await;
    let peer = live_peer(&pool, g.url()).await;
    let id = seed_plain_inbound(&pool, "chan-held", "c1", user).await;
    abandon(&pool, id, peer.id, 50).await;
    let exec = row(&pool, id).await.execution;
    let p = process(&pool);
    let rec = with_probe(p.recovery(3, 3600), g.url());
    recover_startup(&rec, Phase1Gate::new().signal())
        .await
        .unwrap();
    untouched(&pool, id, peer.id, exec).await;
    // The frozen-owner net: alive by heartbeat and lock, but its lease lapsed.
    abandon(&pool, id, peer.id, -1).await;
    recover_pass(&rec).await.unwrap();
    assert_taken_over(&p, id).await;
}

#[tokio::test]
async fn nil_owner_rows_are_claimed_by_the_next_pass() {
    let _m = METRICS.lock().await;
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-nil", "none").await;
    let user = insert_active_user(&pool).await;
    let id = seed_plain_inbound(&pool, "chan-nil", "c1", user).await;
    abandon(&pool, id, turn_store::NIL_OWNER, -1).await;
    let p = process(&pool);
    recover_pass(&p.recovery(3, 3600)).await.unwrap();
    assert_taken_over(&p, id).await;
}

#[tokio::test]
async fn the_periodic_pass_resumes_a_dead_owners_running_turn() {
    let _m = METRICS.lock().await;
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-per", "none").await;
    let user = insert_active_user(&pool).await;
    let resumable = seed_plain_inbound(&pool, "chan-per", "c1", user).await;
    let p = process(&pool);
    recover_pass(&p.recovery(3, 3600)).await.unwrap();
    // Single-mode change 1: the periodic pass resumes under the original id (it ended `interrupted` before HA R3).
    assert_taken_over(&p, resumable).await;
    until_ended(&pool, resumable).await;

    // Without `with_resume` (max_resumes 0) it still ends `interrupted`.
    let plain = seed_plain_inbound(&pool, "chan-per", "c2", user).await;
    let counts = recover_pass(&Recovery::new(
        p.deps.clone(),
        p.sink.clone(),
        Duration::from_secs(900),
    ))
    .await
    .unwrap();
    assert_eq!(counts.interrupted, 1, "{counts:?}");
    assert_interrupted_not_resumed(&p, plain).await;
}

#[tokio::test]
async fn a_resumed_rows_pending_approvals_are_cancelled_in_the_claim_transaction() {
    let _m = METRICS.lock().await;
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-appr", "none").await;
    let user = insert_active_user(&pool).await;
    let id = seed_plain_inbound(&pool, "chan-appr", "c1", user).await;
    let approval = pending_approval(&pool, "chan-appr", user, &id.to_string(), None, 300).await;
    let p = process(&pool);
    // The seeded transcript ends at the input (no dangling tool call), so the resumed body's own per-call cancel (`resume.rs`) never
    // runs: only the claim transaction can have cancelled the approval.
    p.startup(3).await;
    assert_taken_over(&p, id).await;
    assert_eq!(
        approval_state(&pool, approval).await,
        cancelled_by_restart()
    );
}

#[tokio::test]
async fn two_recoverers_race_for_one_row_and_exactly_one_resumes() {
    let _m = METRICS.lock().await;
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-race", "none").await;
    let user = insert_active_user(&pool).await;
    let mut ids = Vec::new();
    for k in 0..5 {
        ids.push(seed_plain_inbound(&pool, "chan-race", &format!("c{k}"), user).await);
    }
    let before: Vec<i32> = {
        let mut v = Vec::new();
        for id in &ids {
            v.push(row(&pool, *id).await.execution);
        }
        v
    };
    let (a, b) = (process(&pool), process(&pool));
    // Both are registered replicas: the row a winner holds is a live owner's, whatever its (fresh) lease.
    register_row(&pool, a.id()).await;
    register_row(&pool, b.id()).await;
    let (ra, rb) = (a.recovery(3, 3600), b.recovery(3, 3600));
    let (x, y) = tokio::join!(
        recover_startup(&ra, Phase1Gate::new().signal()),
        recover_startup(&rb, Phase1Gate::new().signal())
    );
    x.unwrap();
    y.unwrap();
    for (id, exec) in ids.iter().zip(before) {
        let r = row(&pool, *id).await;
        assert_eq!((r.resume_count, r.execution), (1, exec + 1), "{r:?}");
        assert!(
            r.owner_instance == a.id() || r.owner_instance == b.id(),
            "{r:?}"
        );
    }
}

#[tokio::test]
async fn a_recorded_user_cancel_stops_a_dead_owners_turn_from_resuming() {
    let _m = METRICS.lock().await;
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-cancel", "none").await;
    let user = insert_active_user(&pool).await;
    let owner = Uuid::new_v4();
    register_row(&pool, owner).await;
    ci::mark_stopped(&pool, owner).await.unwrap();
    let id = seed_plain_inbound(&pool, "chan-cancel", "c1", user).await;
    abandon(&pool, id, owner, 50).await;
    sqlx::query("INSERT INTO authz_audit (principal, verb, resource, verdict, reason) VALUES ($1, 'invoke', $2, 'allow', 'turn cancelled by principal')")
        .bind(user)
        .bind(format!("turn:{id}"))
        .execute(&pool)
        .await
        .unwrap();
    let p = process(&pool);
    let refused = resumes_total("inbound", "refused");
    recover_claims(&p.recovery(3, 3600)).await.unwrap();
    assert_interrupted_not_resumed(&p, id).await;
    assert_eq!(resumes_total("inbound", "refused") - refused, 1);
}

/// A probe that fails `fails` times, then answers `then`.
struct Flaky {
    fails: std::sync::atomic::AtomicU32,
    then: bool,
    calls: std::sync::atomic::AtomicU32,
}

#[async_trait::async_trait]
impl LockProbe for Flaky {
    async fn takeable(&self, _owner: Uuid) -> anyhow::Result<bool> {
        use std::sync::atomic::Ordering::SeqCst;
        self.calls.fetch_add(1, SeqCst);
        if self.fails.load(SeqCst) > 0 {
            self.fails.fetch_sub(1, SeqCst);
            anyhow::bail!("the probe connection is down");
        }
        Ok(self.then)
    }
}

fn flaky(fails: u32, then: bool) -> Arc<Flaky> {
    Arc::new(Flaky {
        fails: std::sync::atomic::AtomicU32::new(fails),
        then,
        calls: Default::default(),
    })
}

#[tokio::test]
async fn a_probe_error_skips_that_owner_for_the_pass_and_touches_nothing_of_its_rows() {
    let _m = METRICS.lock().await;
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-perr", "none").await;
    let user = insert_active_user(&pool).await;
    let owner = Uuid::new_v4();
    register_row(&pool, owner).await; // alive by its row: only the probe could say otherwise
    let id = seed_plain_inbound(&pool, "chan-perr", "c1", user).await;
    abandon(&pool, id, owner, 50).await;
    let approval = pending_approval(&pool, "chan-perr", user, &id.to_string(), None, 300).await;
    let exec = row(&pool, id).await.execution;
    let p = process(&pool);
    let rec = p.recovery(3, 3600).with_claims(ClaimPolicy {
        probe: flaky(100, true),
        ..ClaimPolicy::local()
    });
    recover_pass(&rec)
        .await
        .expect("a probe error is skipped, not the pass's error");
    untouched(&pool, id, owner, exec).await;
    assert_eq!(approval_state(&pool, approval).await.0, "pending");
}

#[tokio::test]
async fn the_startup_pass_skips_an_owner_whose_probe_fails_and_the_next_pass_claims_it() {
    let _m = METRICS.lock().await;
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-retry-probe", "none").await;
    let user = insert_active_user(&pool).await;
    let owner = Uuid::new_v4();
    register_row(&pool, owner).await;
    let id = seed_plain_inbound(&pool, "chan-retry-probe", "c1", user).await;
    abandon(&pool, id, owner, 50).await;
    let exec = row(&pool, id).await.execution;
    let p = process(&pool);
    let probe = flaky(1, true);
    let rec = p.recovery(3, 3600).with_claims(ClaimPolicy {
        probe: probe.clone(),
        ..ClaimPolicy::local()
    });
    recover_startup(&rec, Phase1Gate::new().signal())
        .await
        .expect("a failed probe is skipped, not returned");
    assert_eq!(probe.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    untouched(&pool, id, owner, exec).await;
    recover_pass(&rec).await.unwrap();
    assert_taken_over(&p, id).await;
}

#[tokio::test]
async fn restart_end_states_are_unchanged_in_single_mode() {
    let _m = METRICS.lock().await;
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-end", "none").await;
    let user = insert_active_user(&pool).await;
    let p = process(&pool);
    let mut rx = attach_frames(&p, "chan-end");
    // A dead owner's rows: a resumable running row, a non-resumable one, a young queued row, an old queued row.
    let resumable = seed_plain_inbound(&pool, "chan-end", "c-res", user).await;
    let not_resumable = seed_plain_inbound(&pool, "chan-end", "c-nores", user).await;
    sqlx::query("UPDATE turn SET resume = NULL WHERE id = $1")
        .bind(not_resumable)
        .execute(&pool)
        .await
        .unwrap();
    let young = seed_queued(&pool, "chan-end", "c-young", user, 5).await;
    let old = seed_queued(&pool, "chan-end", "c-old", user, 2000).await;
    // Their pending approvals, one of a dead agent run, and one that names no turn and no run.
    let a_res = pending_approval(&pool, "chan-end", user, &resumable.to_string(), None, 300).await;
    let a_nores = pending_approval(
        &pool,
        "chan-end",
        user,
        &not_resumable.to_string(),
        None,
        300,
    )
    .await;
    let conv = conversation_of(&pool, "chan-end", "c-run", user).await;
    let run = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO agent_run (id, profile, mode, principal, conversation_id, channel_instance_id, conversation_ref, \
            parent_turn_id, parent_tool_use_id, status, profile_snapshot, effective_tools, task_text, owner_instance) \
         VALUES ($1, 'general', 'foreground', $2, $3, 'chan-end', 'c-run', $4, 'u', 'running', '{}', '[]', '', $5)",
    )
    .bind(run)
    .bind(user)
    .bind(conv.0)
    .bind(Uuid::new_v4().to_string())
    .bind(Uuid::new_v4())
    .execute(&pool)
    .await
    .unwrap();
    let a_run = pending_approval(&pool, "chan-end", user, "nonesuch", Some(run), 300).await;
    let counts = p.startup(3).await;
    assert_eq!(
        counts,
        RecoveryCounts {
            resumed: 1,
            interrupted: 1,
            expired: 1
        },
    );
    assert_taken_over(&p, resumable).await;
    assert_interrupted_not_resumed(&p, not_resumable).await;
    assert_eq!(
        until_ended(&pool, old).await.end_reason,
        Some(EndReason::Expired)
    );
    let y = row(&pool, young).await;
    assert_eq!(
        (y.owner_instance, y.execution),
        (p.id(), 1),
        "the young queued row is taken over to run: {y:?}"
    );
    for a in [a_res, a_nores, a_run] {
        assert_eq!(
            approval_state(&pool, a).await,
            cancelled_by_restart(),
            "{a}"
        );
    }
    let ends = ends_on(&mut rx);
    let coded: Vec<_> = ends
        .iter()
        .filter(|(t, _, _)| *t == not_resumable.to_string())
        .collect();
    assert_eq!(coded.len(), 1, "{ends:?}");
    assert_eq!(coded[0].1, "coordinator_restarted");
}

#[tokio::test]
async fn an_unattributable_pending_approval_survives_restart_until_it_is_stale() {
    let _m = METRICS.lock().await;
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-stale", "none").await;
    let user = insert_active_user(&pool).await;
    let fresh = pending_approval(&pool, "chan-stale", user, "keyonly-1", None, 300).await;
    let recent = pending_approval(&pool, "chan-stale", user, "keyonly-2", None, -29).await;
    let stale = pending_approval(&pool, "chan-stale", user, "keyonly-3", None, -31).await;
    let p = process(&pool);
    p.startup(3).await;
    assert_eq!(approval_state(&pool, fresh).await.0, "pending");
    assert_eq!(approval_state(&pool, recent).await.0, "pending");
    assert_eq!(approval_state(&pool, stale).await, cancelled_by_restart());
}

#[tokio::test]
async fn a_replica_without_a_session_waits_one_stagger_before_claiming() {
    let _m = METRICS.lock().await;
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-stag", "none").await;
    let user = insert_active_user(&pool).await;
    let id = seed_plain_inbound(&pool, "chan-stag", "c1", user).await;
    let exec = row(&pool, id).await.execution;
    let owner = row(&pool, id).await.owner_instance;
    let policy = || ClaimPolicy {
        preference: Arc::new(ClaimPreference::new(Duration::from_millis(300))),
        ..ClaimPolicy::local()
    };
    let p = process(&pool);
    let rec = p.recovery(3, 3600).with_claims(policy());
    let counts = recover_pass(&rec).await.unwrap();
    assert_eq!(counts, RecoveryCounts::default());
    untouched(&pool, id, owner, exec).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    recover_pass(&rec).await.unwrap();
    assert_taken_over(&p, id).await;

    // A replica holding a session of the row's channel instance claims at once.
    let other = seed_plain_inbound(&pool, "chan-stag", "c2", user).await;
    let q = process(&pool);
    let _frames = attach_frames(&q, "chan-stag");
    let rec = q.recovery(3, 3600).with_claims(policy());
    recover_pass(&rec).await.unwrap();
    assert_taken_over(&q, other).await;

    // The startup pass never staggers.
    let third = seed_plain_inbound(&pool, "chan-stag", "c3", user).await;
    let r = process(&pool);
    let rec = r.recovery(3, 3600).with_claims(policy());
    recover_startup(&rec, Phase1Gate::new().signal())
        .await
        .unwrap();
    assert_taken_over(&r, third).await;
}

// ---------- decisions ----------

#[tokio::test]
async fn max_resumes_zero_is_exactly_todays_pass() {
    let _m = METRICS.lock().await;
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-zero", "none").await;
    let user = insert_active_user(&pool).await;
    let (id, conv, _) = seed_inbound(&pool, "chan-zero", "c1", user, |i| {
        inbound_patch(i, None, 0)
    })
    .await;
    // An unanswered tool_use after the input: today's pass heals it.
    kubeclaw_store::conversation::append_message(
        &pool,
        conv,
        "assistant",
        &json!([{"type": "tool_use", "id": "tu-1", "name": "mail__send", "input": {}}]),
        None,
    )
    .await
    .unwrap();
    let p = process(&pool);
    let (exhausted, resumed) = (
        resumes_total("inbound", "exhausted"),
        resumes_total("inbound", "resumed"),
    );
    let counts = p.startup(0).await;
    assert_eq!(
        counts,
        RecoveryCounts {
            resumed: 0,
            interrupted: 1,
            expired: 0
        }
    );
    let r = until_ended(&pool, id).await;
    assert_eq!(
        (r.end_reason, r.resume_count, r.end_routed_at.is_some()),
        (Some(EndReason::Interrupted), 0, true),
        "{r:?}"
    );
    let tools: Vec<serde_json::Value> = sqlx::query_scalar(
        "SELECT content FROM message WHERE conversation_id = $1 AND role = 'tool'",
    )
    .bind(conv.0)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(tools.len(), 1, "the heal still ran: {tools:?}");
    assert_eq!(resumes_total("inbound", "exhausted"), exhausted + 1);
    assert_eq!(resumes_total("inbound", "resumed"), resumed);
}

#[tokio::test]
async fn rows_that_cannot_be_resumed_end_interrupted_with_their_label() {
    let _m = METRICS.lock().await;
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-lbl", "none").await;
    let user = insert_active_user(&pool).await;
    let p = process(&pool);

    // not_resumable: no record (the inbound crash before the input commit).
    let none = seed_plain_inbound(&pool, "chan-lbl", "c-none", user).await;
    sqlx::query("UPDATE turn SET resume = NULL WHERE id = $1")
        .bind(none)
        .execute(&pool)
        .await
        .unwrap();
    // too_old: the lease ended longer ago than the age bound.
    let old = seed_plain_inbound(&pool, "chan-lbl", "c-old", user).await;
    abandon(&pool, old, Uuid::new_v4(), -4000).await;
    // exhausted: the count reached the bound.
    let spent = seed_plain_inbound(&pool, "chan-lbl", "c-spent", user).await;
    sqlx::query("UPDATE turn SET resume_count = 3 WHERE id = $1")
        .bind(spent)
        .execute(&pool)
        .await
        .unwrap();
    // advanced: a user row after the input.
    let (advanced, aconv, _) = seed_inbound(&pool, "chan-lbl", "c-adv", user, |i| {
        inbound_patch(i, None, 0)
    })
    .await;
    user_message(&pool, aconv, "a newer message").await;
    // not_resumable: the input row was retracted.
    let (retracted, rconv, rinput) = seed_inbound(&pool, "chan-lbl", "c-ret", user, |i| {
        inbound_patch(i, None, 0)
    })
    .await;
    sqlx::query("UPDATE message SET retracted_at = now(), content = '[]'::jsonb WHERE id = $1")
        .bind(rinput)
        .execute(&pool)
        .await
        .unwrap();
    let _ = rconv;
    // not_resumable: the rows after the input are inconsistent (a tool row first).
    let (inconsistent, iconv, _) = seed_inbound(&pool, "chan-lbl", "c-inc", user, |i| {
        inbound_patch(i, None, 0)
    })
    .await;
    kubeclaw_store::conversation::append_message(
        &pool,
        iconv,
        "tool",
        &json!([{"type": "tool_result", "tool_use_id": "nope", "content": "x", "is_error": false}]),
        None,
    )
    .await
    .unwrap();
    // refused: a recorded user cancel.
    let cancelled = seed_plain_inbound(&pool, "chan-lbl", "c-can", user).await;
    sqlx::query("INSERT INTO authz_audit (principal, verb, resource, verdict, reason) VALUES ($1, 'invoke', $2, 'allow', 'turn cancelled by principal')")
        .bind(user)
        .bind(format!("turn:{cancelled}"))
        .execute(&pool)
        .await
        .unwrap();
    // refused: the principal was deactivated during the downtime.
    let other_user = insert_active_user(&pool).await;
    let deactivated = seed_plain_inbound(&pool, "chan-lbl", "c-off", other_user).await;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(other_user)
        .execute(&pool)
        .await
        .unwrap();
    // refused: the sender's identity needs a re-link.
    let (relink, _, _) = seed_inbound(&pool, "chan-lbl", "c-rel", user, |i| {
        inbound_patch(i, Some("weak-1"), 0)
    })
    .await;
    sqlx::query("INSERT INTO identity (provider, subject, user_id, needs_relink) VALUES ('channel:chan-lbl', 'weak-1', $1, true)")
        .bind(user)
        .execute(&pool)
        .await
        .unwrap();

    let labels = [
        "not_resumable",
        "too_old",
        "exhausted",
        "advanced",
        "refused",
        "resumed",
        "failed",
    ];
    let before: Vec<u64> = labels.map(|l| resumes_total("inbound", l)).to_vec();
    let counts = p.startup(3).await;
    assert_eq!(counts.interrupted, 9, "{counts:?}");
    for id in [
        none,
        old,
        spent,
        advanced,
        retracted,
        inconsistent,
        cancelled,
        deactivated,
        relink,
    ] {
        assert_interrupted_not_resumed(&p, id).await;
    }
    let delta: Vec<u64> = labels
        .map(|l| resumes_total("inbound", l))
        .iter()
        .zip(&before)
        .map(|(a, b)| a - b)
        .collect();
    // not_resumable: none, retracted, inconsistent; too_old 1; exhausted 1; advanced 1; refused: cancelled, deactivated, relink.
    assert_eq!(delta, vec![3, 1, 1, 1, 3, 0, 0], "{labels:?}");
    for id in [
        none,
        old,
        spent,
        advanced,
        retracted,
        inconsistent,
        cancelled,
        deactivated,
        relink,
    ] {
        assert!(
            row(&pool, id).await.end_routed_at.is_some(),
            "the End was sent for {id}"
        );
    }
}

#[tokio::test]
async fn a_group_conversation_refused_under_the_current_policy_is_not_resumed() {
    let _m = METRICS.lock().await;
    let (pool, _g) = test_pool().await;
    // adapter_attested: only DIRECT (or GROUP under the members policy) passes; kind 0 (unspecified) is refused.
    insert_instance(&pool, "chan-grp", "adapter_attested").await;
    let user = insert_active_user(&pool).await;
    let refused = seed_plain_inbound(&pool, "chan-grp", "c-refused", user).await;
    let direct = kubeclaw_proto::channel::ConversationKind::Direct as i32;
    let (allowed, _, _) = seed_inbound(&pool, "chan-grp", "c-direct", user, |i| {
        inbound_patch(i, None, direct)
    })
    .await;
    let p = process(&pool);
    let (refused_before, resumed_before) = (
        resumes_total("inbound", "refused"),
        resumes_total("inbound", "resumed"),
    );
    p.startup(3).await;
    assert_interrupted_not_resumed(&p, refused).await;
    let r = until_ended(&pool, allowed).await;
    assert_eq!(
        r.resume_count, 1,
        "a DIRECT conversation passes the gate: {r:?}"
    );
    assert_eq!(resumes_total("inbound", "refused"), refused_before + 1);
    assert_eq!(resumes_total("inbound", "resumed"), resumed_before + 1);
}

#[tokio::test]
async fn scheduled_rows_are_gated_by_the_schedule_and_its_last_turn() {
    let _m = METRICS.lock().await;
    let (pool, _g) = test_pool().await;
    let p = process(&pool);
    // Healthy `pre_input`: resumed from scratch.
    let (user, channel, schedule, conv) = schedule_world(&pool).await;
    let pre = seed_running_row(
        &pool,
        TurnKind::Scheduled,
        &channel,
        common::WATCH_CONV,
        user.0,
        conv,
        schedule.0.to_string(),
        Some(ResumeRecord::pre_input(schedule.0)),
    )
    .await;
    set_last_turn(&pool, schedule, pre).await;
    // `input` phase: the user row is committed.
    let (user2, channel2, schedule2, conv2) = schedule_world(&pool).await;
    let input = seed_running_row(
        &pool,
        TurnKind::Scheduled,
        &channel2,
        common::WATCH_CONV,
        user2.0,
        conv2,
        schedule2.0.to_string(),
        Some(ResumeRecord::pre_input(schedule2.0)),
    )
    .await;
    set_last_turn(&pool, schedule2, input).await;
    let mid = user_message(&pool, conv2, "check the fare").await;
    assert!(turn_store::merge_resume(
        &pool,
        &row_fence(&pool, input).await,
        &ResumePatch {
            phase: Some(ResumePhase::Input),
            input_last_id: Some(mid),
            user_message_id: Some(mid),
            ..Default::default()
        }
    )
    .await
    .unwrap());
    // Cancelled schedule.
    let (u3, c3, s3, v3) = schedule_world(&pool).await;
    let cancelled = seed_running_row(
        &pool,
        TurnKind::Scheduled,
        &c3,
        common::WATCH_CONV,
        u3.0,
        v3,
        s3.0.to_string(),
        Some(ResumeRecord::pre_input(s3.0)),
    )
    .await;
    set_last_turn(&pool, s3, cancelled).await;
    sqlx::query("UPDATE schedule SET cancelled_at = now(), cancelled_by = 'test' WHERE id = $1")
        .bind(s3.0)
        .execute(&pool)
        .await
        .unwrap();
    // Failed schedule.
    let (u4, c4, s4, v4) = schedule_world(&pool).await;
    let failed = seed_running_row(
        &pool,
        TurnKind::Scheduled,
        &c4,
        common::WATCH_CONV,
        u4.0,
        v4,
        s4.0.to_string(),
        Some(ResumeRecord::pre_input(s4.0)),
    )
    .await;
    set_last_turn(&pool, s4, failed).await;
    sqlx::query("UPDATE schedule SET failed_reason = 'denied' WHERE id = $1")
        .bind(s4.0)
        .execute(&pool)
        .await
        .unwrap();
    // A later fire: last_turn_id names another turn.
    let (u5, c5, s5, v5) = schedule_world(&pool).await;
    let stale = seed_running_row(
        &pool,
        TurnKind::Scheduled,
        &c5,
        common::WATCH_CONV,
        u5.0,
        v5,
        s5.0.to_string(),
        Some(ResumeRecord::pre_input(s5.0)),
    )
    .await;
    set_last_turn(&pool, s5, Uuid::new_v4()).await;
    // Authorization revoked.
    let (u6, c6, s6, v6) = schedule_world(&pool).await;
    let revoked = seed_running_row(
        &pool,
        TurnKind::Scheduled,
        &c6,
        common::WATCH_CONV,
        u6.0,
        v6,
        s6.0.to_string(),
        Some(ResumeRecord::pre_input(s6.0)),
    )
    .await;
    set_last_turn(&pool, s6, revoked).await;
    sqlx::query("DELETE FROM role_permission WHERE resource = $1")
        .bind(common::schedule_resource(s6))
        .execute(&pool)
        .await
        .unwrap();

    let (resumed, refused) = (
        resumes_total("scheduled", "resumed"),
        resumes_total("scheduled", "refused"),
    );
    let schedules_before: i64 =
        sqlx::query_scalar("SELECT count(*) FROM schedule WHERE next_fire_at <= now()")
            .fetch_one(&pool)
            .await
            .unwrap();
    p.startup(3).await;
    for id in [pre, input] {
        until_ended(&pool, id).await;
        assert_taken_over(&p, id).await;
    }
    for id in [cancelled, failed, stale, revoked] {
        assert_interrupted_not_resumed(&p, id).await;
    }
    assert_eq!(resumes_total("scheduled", "resumed"), resumed + 2);
    assert_eq!(resumes_total("scheduled", "refused"), refused + 4);
    // The resume decision writes no schedule state: nothing advanced, no failure recorded by it.
    let schedules_after: i64 =
        sqlx::query_scalar("SELECT count(*) FROM schedule WHERE next_fire_at <= now()")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(schedules_before, schedules_after);
    let still_unfailed: Option<String> =
        sqlx::query_scalar("SELECT failed_reason FROM schedule WHERE id = $1")
            .bind(s6.0)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        still_unfailed, None,
        "a deny refuses the resume only; the next fire marks the schedule failed"
    );
}

#[tokio::test]
async fn a_follow_up_resumes_only_while_its_task_is_delivered() {
    let _m = METRICS.lock().await;
    let (pool, _g) = test_pool().await;
    let t = common::task_world(&pool, json!({"tasks": true}), true).await;
    let p = process(&pool);
    let mut seeded = Vec::new();
    for (name, status) in [
        ("ok", "delivered"),
        ("refused", "refused"),
        ("pending", "pending"),
    ] {
        // One conversation per row: each row holds its own slot.
        let task = common::completed_task(
            &pool,
            t.principal,
            name,
            name,
            json!([{"type": "text", "text": "done"}]),
            false,
        )
        .await;
        sqlx::query("UPDATE task SET delivery_status = $2 WHERE id = $1")
            .bind(task.id.0)
            .bind(status)
            .execute(&pool)
            .await
            .unwrap();
        let conv = kubeclaw_store::conversation::load_conversation(&pool, "chan-1", name)
            .await
            .unwrap()
            .unwrap();
        let mid = kubeclaw_store::conversation::append_message(
            &pool,
            conv,
            "tool",
            &json!([{"type": "tool_result", "tool_use_id": name, "content": "x"}]),
            None,
        )
        .await
        .unwrap();
        let id = seed_running_row(
            &pool,
            TurnKind::TaskResult,
            "chan-1",
            name,
            t.principal.0,
            conv,
            task.id.0.to_string(),
            None,
        )
        .await;
        assert!(turn_store::merge_resume(
            &pool,
            &row_fence(&pool, id).await,
            &ResumePatch {
                phase: Some(ResumePhase::Input),
                input_last_id: Some(mid),
                task_ids: Some(vec![task.id.0]),
                ..Default::default()
            }
        )
        .await
        .unwrap());
        seeded.push((name, id));
    }
    let (resumed, refused) = (
        resumes_total("task_result", "resumed"),
        resumes_total("task_result", "refused"),
    );
    p.startup(3).await;
    for (name, id) in &seeded {
        let r = until_ended(&pool, *id).await;
        assert_eq!(
            r.resume_count,
            u8::from(*name == "ok") as i32,
            "{name}: {r:?}"
        );
    }
    assert_eq!(resumes_total("task_result", "resumed"), resumed + 1);
    assert_eq!(resumes_total("task_result", "refused"), refused + 2);
}

#[tokio::test]
async fn an_inbound_row_is_taken_over_with_its_slot_reserved_before_the_gate_fires() {
    let _m = METRICS.lock().await;
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-slot", "none").await;
    let user = insert_active_user(&pool).await;
    let id = seed_plain_inbound(&pool, "chan-slot", "c1", user).await;
    let p = process(&pool);
    let key = SlotKey::new("chan-slot", "c1");
    let resumed = resumes_total("inbound", "resumed");

    let gate = Phase1Gate::new();
    // The watcher is woken by the gate firing, before the detached run (spawned after it) is first polled (current-thread runtime).
    let watcher = {
        let (gate, control, key) = (gate.clone(), p.deps.turn_control.clone(), key.clone());
        tokio::spawn(async move {
            gate.wait().await;
            control.key_busy(&key)
        })
    };
    recover_startup(&p.recovery(3, 3600), gate.signal())
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(60), watcher)
            .await
            .expect("the gate never fired")
            .unwrap(),
        "the resumed row's slot is reserved when the gate fires"
    );
    until_ended(&pool, id).await;
    assert_taken_over(&p, id).await;
    assert_eq!(resumes_total("inbound", "resumed"), resumed + 1);
}

#[tokio::test]
async fn a_resumable_row_whose_key_is_held_ends_interrupted_refused_and_leaves_no_queue_entry() {
    let _m = METRICS.lock().await;
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-busy", "none").await;
    let user = insert_active_user(&pool).await;
    let id = seed_plain_inbound(&pool, "chan-busy", "c1", user).await;
    let p = process(&pool);
    // Something already runs on the key (as if a live turn beat recovery to it).
    let key = SlotKey::new("chan-busy", "c1");
    let held = p
        .deps
        .turn_control
        .try_start(
            key.clone(),
            kubeclaw_coordinator::turn::control::Admission {
                turn_id: Uuid::new_v4().to_string(),
                owner: kubeclaw_coordinator::turn::control::Owner::new(
                    kubeclaw_store::PrincipalId(user),
                    "",
                ),
                idempotency_key: None,
            },
        )
        .expect("idle key");
    let (resumed, refused) = (
        resumes_total("inbound", "resumed"),
        resumes_total("inbound", "refused"),
    );
    p.startup(3).await;
    let r = until_ended(&pool, id).await;
    assert_eq!(
        (r.end_reason, r.resume_count, r.end_routed_at.is_some()),
        (Some(EndReason::Interrupted), 1, true),
        "{r:?}"
    );
    assert_eq!(
        resumes_total("inbound", "resumed"),
        resumed + 1,
        "the takeover counts"
    );
    assert_eq!(resumes_total("inbound", "refused"), refused + 1);
    drop(held);
    assert!(
        p.deps
            .turn_control
            .try_start(
                key,
                kubeclaw_coordinator::turn::control::Admission {
                    turn_id: Uuid::new_v4().to_string(),
                    owner: kubeclaw_coordinator::turn::control::Owner::new(
                        kubeclaw_store::PrincipalId(user),
                        ""
                    ),
                    idempotency_key: None,
                }
            )
            .is_some(),
        "no phantom waiter holds the key"
    );
}

/// The takeover hands the row to the resumed body (turn resume T3): the model is called, the turn ends `completed` under its own id with
/// its ordinary End, and nothing counts as a body-entry `failed`. (The body's own cells are in `turn_resume.rs`.)
#[tokio::test]
async fn a_taken_over_row_runs_the_resumed_body_and_completes_under_its_own_id() {
    let _m = METRICS.lock().await;
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-stub", "none").await;
    let user = insert_active_user(&pool).await;
    let id = seed_plain_inbound(&pool, "chan-stub", "c1", user).await;
    let llm = Arc::new(FakeLlm::scripted(vec![vec![
        StreamEvent::TextDelta("resumed reply".into()),
        StreamEvent::End {
            stop_reason: "end_turn".into(),
        },
    ]]));
    let p = process_with_llm(&pool, llm.clone());
    let (failed, resumed) = (
        resumes_total("inbound", "failed"),
        resumes_total("inbound", "resumed"),
    );
    p.startup(3).await;
    let r = until_ended(&pool, id).await;
    assert_eq!(
        (r.end_reason, r.resume_count),
        (Some(EndReason::Completed), 1),
        "{r:?}"
    );
    assert_eq!(r.owner_instance, p.id());
    assert_eq!(
        llm.requests().len(),
        1,
        "the resumed turn made its model call"
    );
    assert_eq!(resumes_total("inbound", "failed"), failed);
    assert_eq!(resumes_total("inbound", "resumed"), resumed + 1);
}

// ---------- gating ----------

#[tokio::test]
async fn the_scheduler_waits_for_the_gate_and_runs_after_a_phase_1_error_or_the_cap() {
    let (pool, _g) = test_pool().await;
    let deps = Arc::new(common::test_deps(pool.clone()));
    let (_principal, _channel, schedule) = common::due_schedule_fixture(&pool).await;
    let fired = |pool: PgPool| async move {
        let last: Option<String> =
            sqlx::query_scalar("SELECT last_turn_id FROM schedule WHERE id = $1")
                .bind(schedule.0)
                .fetch_one(&pool)
                .await
                .unwrap();
        last.is_some()
    };

    let gate = Phase1Gate::new();
    // Registered when CALLED: the loop is in the registry before anything polls the future.
    let scheduler = kubeclaw_coordinator::schedule::run_scheduler(deps.clone(), gate.clone());
    let mut text = String::new();
    kubeclaw_coordinator::supervise::render(&mut text);
    assert!(
        text.contains("kubeclaw_loop_running{loop=\"scheduler\"}"),
        "{text}"
    );
    let handle = tokio::spawn(scheduler);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(
        !fired(pool.clone()).await,
        "no scheduler tick before phase 1 ends"
    );

    // Phase 1 fails (its task returns an error / panics): the signal still opens the gate.
    let signal = gate.signal();
    let phase1 = tokio::spawn(async move {
        let _signal = signal;
        Err::<(), anyhow::Error>(anyhow::anyhow!("claim failed"))
    });
    let _ = phase1.await;
    let mut ticked = false;
    for _ in 0..200 {
        if fired(pool.clone()).await {
            ticked = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(ticked, "the scheduler ticks after a phase 1 error");
    handle.abort();

    // The 30 s cap (shortened): `serve` fires the gate itself.
    let (_p2, _c2, schedule2) = common::due_schedule_fixture(&pool).await;
    let gate = Phase1Gate::new();
    let handle = tokio::spawn(kubeclaw_coordinator::schedule::run_scheduler(
        deps.clone(),
        gate.clone(),
    ));
    assert!(
        !kubeclaw_coordinator::turn::durable::wait_gate_or_fire(&gate, Duration::from_millis(200))
            .await
    );
    let mut ticked = false;
    for _ in 0..200 {
        let last: Option<String> =
            sqlx::query_scalar("SELECT last_turn_id FROM schedule WHERE id = $1")
                .bind(schedule2.0)
                .fetch_one(&pool)
                .await
                .unwrap();
        if last.is_some() {
            ticked = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(ticked, "the scheduler ticks after the cap");
    handle.abort();
}

#[tokio::test]
async fn a_failing_phase_1_still_fires_the_gate() {
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let healthy = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
        .unwrap();
    let broken = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
        .unwrap();
    // Recovery's own pool is closed: its claim transaction cannot begin.
    let p = process(&broken);
    broken.close().await;
    let _ = healthy;
    let gate = Phase1Gate::new();
    let r = recover_startup(&p.recovery(3, 3600), gate.signal()).await;
    assert!(r.is_err(), "{r:?}");
    assert!(gate.is_fired(), "an error return fires the gate");
}

// ---------- shutdown flag ----------

/// An LLM that announces the call, waits for a permit and then fails.
struct FailingLlm {
    started: tokio::sync::mpsc::UnboundedSender<()>,
    release: Arc<tokio::sync::Semaphore>,
}

#[async_trait::async_trait]
impl LlmProvider for FailingLlm {
    async fn complete(&self, _req: CompletionRequest) -> anyhow::Result<CompletionStream> {
        let _ = self.started.send(());
        self.release.acquire().await.expect("open").forget();
        anyhow::bail!("provider down")
    }
}

fn failing_llm() -> (
    Arc<FailingLlm>,
    tokio::sync::mpsc::UnboundedReceiver<()>,
    Arc<tokio::sync::Semaphore>,
) {
    let (started, rx) = tokio::sync::mpsc::unbounded_channel();
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    (
        Arc::new(FailingLlm {
            started,
            release: release.clone(),
        }),
        rx,
        release,
    )
}

#[tokio::test]
async fn the_row_guard_drop_write_is_skipped_during_the_drain() {
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-guard", "none").await;
    let user = insert_active_user(&pool).await;
    let conv = conversation_of(&pool, "chan-guard", "c1", user).await;
    let control = Arc::new(kubeclaw_coordinator::turn::control::TurnControl::new(
        Duration::from_secs(60),
    ));
    let mut ids = Vec::new();
    for _ in 0..2 {
        let id = seed_running_row(
            &pool,
            TurnKind::Scheduled,
            "chan-guard",
            "c1",
            user,
            conv,
            Uuid::new_v4().to_string(),
            None,
        )
        .await;
        abandon(&pool, id, Uuid::new_v4(), 50).await;
        ids.push(id);
    }
    // Not draining: the abnormal drop ends the row `failed`.
    drop(TurnRowGuard::new(
        &pool,
        &control,
        Some(kubeclaw_store::fence::Fence::of(&row(&pool, ids[0]).await)),
    ));
    until_row(&pool, ids[0], "failed", |r| {
        r.end_reason == Some(EndReason::Failed)
    })
    .await;
    // Draining: the row stays `running`.
    control.shutdown();
    drop(TurnRowGuard::new(
        &pool,
        &control,
        Some(kubeclaw_store::fence::Fence::of(&row(&pool, ids[1]).await)),
    ));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(row(&pool, ids[1]).await.state, TurnState::Running);
}

/// Runs one turn of `kind` whose provider fails after `shutdown` was (or was not) called, and returns its row.
async fn failing_scheduled_turn(draining: bool) -> TurnRow {
    use kubeclaw_coordinator::schedule::{fire_due_schedules, FireOutcome};
    let (pool, _g) = test_pool().await;
    let (llm, mut started, release) = failing_llm();
    let p = process_with_llm(&pool, llm);
    let (_principal, channel, schedule) = common::due_schedule_fixture(&pool).await;
    let results = fire_due_schedules(&p.deps, chrono::Utc::now() + chrono::Duration::seconds(1))
        .await
        .unwrap();
    assert_eq!(results, vec![(schedule, FireOutcome::Ran)]);
    tokio::time::timeout(Duration::from_secs(60), started.recv())
        .await
        .expect("the turn never reached the provider")
        .expect("the provider channel closed before the turn reached it");
    let id: Uuid = sqlx::query_scalar("SELECT id FROM turn WHERE kind = 'scheduled'")
        .fetch_one(&pool)
        .await
        .unwrap();
    if draining {
        p.deps.turn_control.shutdown();
    }
    release.add_permits(1);
    p.deps
        .turn_control
        .wait_idle(&SlotKey::new(&channel, common::WATCH_CONV))
        .await;
    if draining {
        tokio::time::sleep(Duration::from_millis(300)).await;
    } else {
        return until_ended(&pool, id).await;
    }
    row(&pool, id).await
}

#[tokio::test]
async fn a_failing_scheduled_turn_ends_failed_but_stays_running_during_the_drain() {
    let r = failing_scheduled_turn(false).await;
    assert_eq!(
        (r.state, r.end_reason),
        (TurnState::Ended, Some(EndReason::Failed)),
        "{r:?}"
    );
    let r = failing_scheduled_turn(true).await;
    assert_eq!(
        r.state,
        TurnState::Running,
        "the failed write is skipped while draining: {r:?}"
    );
}

#[tokio::test]
async fn a_failing_follow_up_stays_running_during_the_drain_and_a_normal_completion_still_ends_completed(
) {
    use kubeclaw_coordinator::task::task_tick;
    let (pool, _g) = test_pool().await;
    let t = common::task_world(&pool, json!({"tasks": true}), true).await;
    common::completed_task(
        &pool,
        t.principal,
        "c1",
        "scan-1",
        json!([{"type": "text", "text": "done"}]),
        false,
    )
    .await;
    let (llm, mut started, release) = failing_llm();
    let sink = Arc::new(common::RecordingSink::default());
    let deps = Arc::new(common::rich_deps(
        pool.clone(),
        llm,
        Arc::new(kubeclaw_coordinator::FakeCapability::new(
            vec![],
            HashMap::new(),
        )),
        sink,
    ));
    task_tick(&deps).await;
    tokio::time::timeout(Duration::from_secs(60), started.recv())
        .await
        .expect("the follow-up never reached the provider")
        .expect("the provider channel closed before the follow-up reached it");
    let id: Uuid = sqlx::query_scalar("SELECT id FROM turn WHERE kind = 'task_result'")
        .fetch_one(&pool)
        .await
        .unwrap();
    deps.turn_control.shutdown();
    release.add_permits(1);
    deps.turn_control
        .wait_idle(&SlotKey::new("chan-1", "c1"))
        .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        row(&pool, id).await.state,
        TurnState::Running,
        "the follow-up's failed write is skipped while draining"
    );
}

#[tokio::test]
async fn a_turn_that_fails_during_the_drain_keeps_its_row_running_and_one_that_completes_ends_completed(
) {
    let (pool, _g) = test_pool().await;
    let (principal, channel, _schedule) = common::due_schedule_fixture(&pool).await;
    for draining in [false, true] {
        let (llm, mut started, release) = failing_llm();
        let p = process_with_llm(&pool, llm);
        let ctx = common::turn_ctx(&pool, principal, &channel, &format!("direct-{draining}")).await;
        let id = Uuid::parse_str(&ctx.turn_id.0).unwrap();
        let mut new = running_row(
            p.id(),
            TurnKind::Inbound,
            id,
            &channel,
            &ctx.conversation_ref,
            principal.0,
            ctx.conversation.0,
            "x".into(),
        );
        new.source_ref = None;
        let mut conn = pool.acquire().await.unwrap();
        turn_store::insert_running(&mut conn, &new).await.unwrap();
        drop(conn);
        let deps = p.deps.clone();
        let run = tokio::spawn(async move {
            kubeclaw_coordinator::turn::run_turn(&deps, ctx, Some("hello".into()), vec![]).await
        });
        tokio::time::timeout(Duration::from_secs(60), started.recv())
            .await
            .expect("the turn never reached the provider")
            .expect("the provider channel closed before the turn reached it");
        if draining {
            p.deps.turn_control.shutdown();
        }
        release.add_permits(1);
        let _ = run.await.unwrap();
        if draining {
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(
                row(&pool, id).await.state,
                TurnState::Running,
                "Finished(Err) skips the row write while draining"
            );
        } else {
            assert_eq!(
                until_ended(&pool, id).await.end_reason,
                Some(EndReason::Failed)
            );
        }
    }
    // A normal completion during the drain still ends `completed` (the flag gates failure writes only).
    let p = process_with_llm(
        &pool,
        Arc::new(FakeLlm::scripted(vec![vec![
            StreamEvent::TextDelta("fine".into()),
            StreamEvent::End {
                stop_reason: "end_turn".into(),
            },
        ]])),
    );
    let ctx = common::turn_ctx(&pool, principal, &channel, "direct-complete").await;
    let id = Uuid::parse_str(&ctx.turn_id.0).unwrap();
    let mut new = running_row(
        p.id(),
        TurnKind::Inbound,
        id,
        &channel,
        &ctx.conversation_ref,
        principal.0,
        ctx.conversation.0,
        "x".into(),
    );
    new.source_ref = None;
    let mut conn = pool.acquire().await.unwrap();
    turn_store::insert_running(&mut conn, &new).await.unwrap();
    drop(conn);
    p.deps.turn_control.shutdown();
    kubeclaw_coordinator::turn::run_turn(&p.deps, ctx, Some("hello".into()), vec![])
        .await
        .unwrap();
    assert_eq!(
        until_ended(&pool, id).await.end_reason,
        Some(EndReason::Completed)
    );
}

// ---------- drain-window End (docs/specs/2026-12-02-v2-runtime-safety.md section 3) ----------

struct DrainCase {
    max_resumes: u32,
    resume_count: i32,
    acks: bool,
    /// A live session attached to the draining process: the End is `Delivered`, not `Buffered`.
    live_session: bool,
    /// Seconds the row's `created_at` is moved into the past.
    age_secs: i64,
    /// The process runs in active mode: every End is a stored outbox row.
    active: bool,
}

impl Default for DrainCase {
    fn default() -> Self {
        Self {
            max_resumes: 3,
            resume_count: 0,
            acks: false,
            live_session: false,
            age_secs: 0,
            active: false,
        }
    }
}

fn text_reply(text: &str) -> Arc<FakeLlm> {
    Arc::new(FakeLlm::scripted(vec![vec![
        StreamEvent::TextDelta(text.into()),
        StreamEvent::End {
            stop_reason: "end_turn".into(),
        },
    ]]))
}

/// Runs one inbound turn to completion on a process that was shut down first (a drain-window completion), and returns what is left.
async fn drain_window_turn(pool: &PgPool, case: &DrainCase) -> (Proc, Uuid, String, TurnRow) {
    let (principal, channel, _schedule) = common::due_schedule_fixture(pool).await;
    let p1 = process_with_llm(pool, text_reply("the drained answer"));
    p1.deps
        .turn_control
        .set_restart_policy(kubeclaw_coordinator::turn::control::RestartPolicy {
            recovery_max_age: Duration::from_secs(900),
            max_resumes: case.max_resumes,
            resume_max_age: Duration::from_secs(3600),
        });
    if case.acks {
        p1.registry.set_instance_acks(&channel, true);
    }
    if case.active {
        ci::register(
            pool,
            &NewInstance {
                id: p1.id(),
                pod_name: "p".into(),
                pod_ip: "10.0.0.7".into(),
                gateway_port: 1,
                admin_port: 2,
                grpc_port: 3,
                tls: false,
                binary_version: "0.1.0".into(),
                schema_version: 118,
                mode: "active".into(),
            },
        )
        .await
        .unwrap();
        kubeclaw_coordinator::channel::outbound_route::install_active(
            pool,
            &p1.registry,
            &p1.sink,
            p1.id(),
        );
    }
    // The instance is known to the registry (its adapter attached once); with no live session the End is only buffered. The held
    // receiver must outlive the turn when the session stays attached.
    let (tx, rx) = tokio::sync::mpsc::channel(64);
    let token = p1
        .registry
        .attach(channel.clone(), Default::default(), tx, "h".into());
    let _live = if case.live_session {
        Some(rx)
    } else {
        p1.registry.disconnect(&channel, &token);
        None
    };
    let ctx = common::turn_ctx(pool, principal, &channel, "drain-conv").await;
    let id = Uuid::parse_str(&ctx.turn_id.0).unwrap();
    let mut new = running_row(
        p1.id(),
        TurnKind::Inbound,
        id,
        &channel,
        &ctx.conversation_ref,
        principal.0,
        ctx.conversation.0,
        "x".into(),
    );
    new.source_ref = None;
    let mut conn = pool.acquire().await.unwrap();
    turn_store::insert_running(&mut conn, &new).await.unwrap();
    drop(conn);
    sqlx::query("UPDATE turn SET resume_count = $2, created_at = created_at - make_interval(secs => $3::float8) WHERE id = $1")
        .bind(id)
        .bind(case.resume_count)
        .bind(case.age_secs as f64)
        .execute(pool)
        .await
        .unwrap();
    // What an inbound turn's resume record carries besides the phase (`run_turn` itself writes the phase and the input ids).
    assert!(turn_store::merge_resume(
        pool,
        &row_fence(pool, id).await,
        &ResumePatch {
            direct: Some(false),
            conversation_kind: Some(0),
            native_identity: Some("alice-native".into()),
            ..Default::default()
        }
    )
    .await
    .unwrap());
    kubeclaw_coordinator::turn::OutboundSink::bind_turn(&*p1.sink, &ctx.turn_id.0, &channel);
    p1.deps.turn_control.shutdown();
    kubeclaw_coordinator::turn::run_turn(&p1.deps, ctx, Some("hello".into()), vec![])
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let r = row(pool, id).await;
    (p1, id, channel, r)
}

#[tokio::test]
async fn a_buffered_end_of_a_drain_window_completion_is_left_running_and_a_second_process_resends_it_once(
) {
    let _m = METRICS.lock().await;
    let (pool, _g) = test_pool().await;
    let (_p1, id, channel, r) = drain_window_turn(&pool, &DrainCase::default()).await;
    assert_eq!(
        r.state,
        TurnState::Running,
        "the row is left for the next process: {r:?}"
    );
    assert!(r.end_routed_at.is_none(), "{r:?}");

    // The next process: startup recovery resumes the row (state 2: the reply is stored) and sends the End once.
    let p2 = process_with_llm(&pool, Arc::new(FakeLlm::scripted(vec![])));
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    p2.registry
        .attach(channel.clone(), Default::default(), tx, "h".into());
    p2.startup(3).await;
    let mut ends = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while ends.is_empty() {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let m = tokio::time::timeout(left, rx.recv())
            .await
            .expect("an End arrives")
            .expect("open")
            .expect("no error");
        if let Some(kubeclaw_proto::channel::coordinator_msg::Payload::OutboundEnd(e)) = m.payload {
            ends.push(e);
        }
    }
    assert_eq!(ends[0].turn_id, id.to_string());
    assert_eq!(ends[0].text, "the drained answer", "{:?}", ends[0]);
    assert!(ends[0].error.is_none());
    let done = until_ended(&pool, id).await;
    assert_eq!(done.end_reason, Some(EndReason::Completed), "{done:?}");
    // The row ends before the End is enqueued (HA R2 W32 ordering), so `end_routed_at` follows the End a moment later.
    until_row(&pool, id, "end_routed", |r| r.end_routed_at.is_some()).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(rx.try_recv().is_err(), "the End is sent exactly once");
}

#[tokio::test]
async fn max_resumes_zero_exhausted_resumes_too_old_acks_and_delivered_ends_complete_as_before() {
    let _m = METRICS.lock().await;
    let cases = [
        (
            "max_resumes 0",
            DrainCase {
                max_resumes: 0,
                ..Default::default()
            },
        ),
        (
            "exhausted",
            DrainCase {
                resume_count: 3,
                ..Default::default()
            },
        ),
        (
            "too old",
            DrainCase {
                age_secs: 3500,
                ..Default::default()
            },
        ),
        (
            "acks",
            DrainCase {
                acks: true,
                ..Default::default()
            },
        ),
        (
            "delivered",
            DrainCase {
                live_session: true,
                ..Default::default()
            },
        ),
    ];
    for (label, case) in cases {
        let (pool, _g) = test_pool().await;
        let (_p1, id, _channel, _r) = drain_window_turn(&pool, &case).await;
        let r = until_ended(&pool, id).await;
        assert_eq!(r.end_reason, Some(EndReason::Completed), "{label}: {r:?}");
    }
}

/// Fix wave A of HA R9 (M4): in active mode the End of a drain-window completion is a stored row, so it is durable: the turn ends
/// `completed` with its End routed, instead of staying `running` for a resume that would find the End already stored. The End row waits
/// for a session of any replica; single mode (the test above) still leaves the row running.
#[tokio::test]
async fn a_stored_end_of_a_drain_window_completion_in_active_mode_is_durable_and_the_turn_ends() {
    let _m = METRICS.lock().await;
    let (pool, _g) = test_pool().await;
    let case = DrainCase {
        active: true,
        ..Default::default()
    };
    let (_p1, id, channel, _r) = drain_window_turn(&pool, &case).await;
    let done = until_ended(&pool, id).await;
    assert_eq!(done.end_reason, Some(EndReason::Completed), "{done:?}");
    until_row(&pool, id, "end_routed", |r| r.end_routed_at.is_some()).await;
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT kind, state FROM channel_outbound WHERE channel_instance_id = $1 AND turn_id = $2",
    )
    .bind(&channel)
    .bind(id.to_string())
    .fetch_all(&pool)
    .await
    .unwrap();
    assert!(
        rows.contains(&("end".to_string(), "pending".to_string())),
        "the End waits as a row: {rows:?}"
    );
}

// ---------- pending_delivery helper ----------

#[tokio::test]
async fn settle_scheduled_pending_clears_on_delivery_or_for_a_non_acks_instance_only() {
    use kubeclaw_coordinator::turn::recovery::settle_scheduled_pending;
    use kubeclaw_coordinator::RouteOutcome;
    let (pool, _g) = test_pool().await;
    let p = process(&pool);
    for (acks, outcome, cleared) in [
        (true, RouteOutcome::Delivered, true),
        (true, RouteOutcome::Buffered, false),
        (false, RouteOutcome::Buffered, true),
        (false, RouteOutcome::Delivered, true),
    ] {
        let (_principal, channel, schedule) = common::due_schedule_fixture(&pool).await;
        p.registry.set_instance_acks(&channel, acks);
        let turn = Uuid::new_v4().to_string();
        sqlx::query("UPDATE schedule SET last_turn_id = $2, pending_delivery = true WHERE id = $1")
            .bind(schedule.0)
            .bind(&turn)
            .execute(&pool)
            .await
            .unwrap();
        let label = format!("{outcome:?}");
        settle_scheduled_pending(&p.deps, &p.sink, &turn, &channel, outcome, None).await;
        let pending: bool =
            sqlx::query_scalar("SELECT pending_delivery FROM schedule WHERE id = $1")
                .bind(schedule.0)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(pending, !cleared, "acks={acks} outcome={label}");
    }
}

// ---------- errata 2026-12-01: start before heal, batches, release, orphan sweep ----------

fn held_slot(
    p: &Proc,
    key: SlotKey,
    turn: &str,
    user: Uuid,
) -> kubeclaw_coordinator::turn::control::SlotGuard {
    p.deps
        .turn_control
        .try_start(
            key,
            kubeclaw_coordinator::turn::control::Admission {
                turn_id: turn.to_string(),
                owner: kubeclaw_coordinator::turn::control::Owner::new(
                    kubeclaw_store::PrincipalId(user),
                    "",
                ),
                idempotency_key: None,
            },
        )
        .expect("idle key")
}

/// Phase 2 starts the detached runs BEFORE the heal and the End sends: with every write to `message` blocked, the heal of an interrupted
/// row cannot finish, yet the resumed row's model call is made.
#[tokio::test]
async fn phase_2_starts_the_resumed_run_before_the_heal_and_the_end_sends() {
    let _m = METRICS.lock().await;
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-order", "none").await;
    let user = insert_active_user(&pool).await;
    let resumable = seed_plain_inbound(&pool, "chan-order", "c-resume", user).await;
    // An interrupted row (no record) with an unanswered tool_use: its heal writes a synthetic result.
    let (cut, conv, _) = seed_inbound(&pool, "chan-order", "c-cut", user, |i| {
        inbound_patch(i, None, 0)
    })
    .await;
    sqlx::query("UPDATE turn SET resume = NULL WHERE id = $1")
        .bind(cut)
        .execute(&pool)
        .await
        .unwrap();
    kubeclaw_store::conversation::append_message(
        &pool,
        conv,
        "assistant",
        &json!([{"type": "tool_use", "id": "tu-1", "name": "mail__send", "input": {}}]),
        None,
    )
    .await
    .unwrap();
    let llm = Arc::new(FakeLlm::scripted(vec![vec![
        StreamEvent::TextDelta("resumed reply".into()),
        StreamEvent::End {
            stop_reason: "end_turn".into(),
        },
    ]]));
    let p = process_with_llm(&pool, llm.clone());
    // Reads pass, every insert into `message` waits for this transaction.
    let mut lock = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE message IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();
    let rec = p.recovery(3, 3600);
    let startup = tokio::spawn(async move {
        recover_startup(&rec, Phase1Gate::new().signal())
            .await
            .unwrap()
    });
    let mut called = false;
    for _ in 0..500 {
        if !llm.requests().is_empty() {
            called = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let blocked = !startup.is_finished();
    lock.rollback().await.unwrap();
    assert!(
        called,
        "the resumed run started while the heal was still blocked"
    );
    assert!(blocked, "the pass itself was still stuck in the heal");
    startup.await.unwrap();
    until_ended(&pool, resumable).await;
    until_ended(&pool, cut).await;
}

/// A refused takeover whose settle write fails is parked under the nil owner with a lapsed lease: the periodic pass claims it and ends it
/// `interrupted`, instead of `renew_leases` keeping it for ever.
#[tokio::test]
async fn a_forced_settle_failure_parks_the_row_and_the_next_periodic_pass_ends_it() {
    let _m = METRICS.lock().await;
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-park", "none").await;
    let user = insert_active_user(&pool).await;
    let id = seed_plain_inbound(&pool, "chan-park", "c1", user).await;
    let p = process(&pool);
    let held = held_slot(
        &p,
        SlotKey::new("chan-park", "c1"),
        &Uuid::new_v4().to_string(),
        user,
    );
    // Ending a row fails (the refusal's `settle_refused_row`); parking only touches owner and lease.
    sqlx::raw_sql(
        "CREATE FUNCTION refuse_end() RETURNS trigger LANGUAGE plpgsql AS $$ \
         BEGIN IF NEW.state = 'ended' THEN RAISE EXCEPTION 'forced failure'; END IF; RETURN NEW; END $$; \
         CREATE TRIGGER refuse_end BEFORE UPDATE ON turn FOR EACH ROW EXECUTE FUNCTION refuse_end();",
    )
    .execute(&pool)
    .await
    .unwrap();
    let rec = p.recovery(3, 3600);
    recover_startup(&rec, Phase1Gate::new().signal())
        .await
        .unwrap();
    let r = row(&pool, id).await;
    assert_eq!(r.state, TurnState::Running, "{r:?}");
    assert_eq!(r.owner_instance, turn_store::NIL_OWNER, "{r:?}");
    assert!(r.lease_until <= chrono::Utc::now(), "{r:?}");
    // The failure is over; the live turn that held the key is gone.
    sqlx::raw_sql("DROP TRIGGER refuse_end ON turn")
        .execute(&pool)
        .await
        .unwrap();
    drop(held);
    // A pass with resume off, as before HA R3: with resume on, the periodic pass now resumes the parked row (single-mode change 1).
    recover_pass(&Recovery::new(
        p.deps.clone(),
        p.sink.clone(),
        Duration::from_secs(900),
    ))
    .await
    .unwrap();
    let r = until_ended(&pool, id).await;
    assert_eq!(r.end_reason, Some(EndReason::Interrupted), "{r:?}");
    let r = until_row(&pool, id, "End routed", |r| r.end_routed_at.is_some()).await;
    assert_eq!(r.resume_count, 1, "{r:?}");
}

/// A `running` row of this process that no live turn holds is ended `interrupted` by the sweep at the second pass; a live turn's row,
/// and a row too young to judge, are left alone.
#[tokio::test]
async fn the_orphan_sweep_ends_an_own_row_nothing_runs_and_leaves_a_live_turns_row() {
    let _m = METRICS.lock().await;
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-sweep", "none").await;
    let user = insert_active_user(&pool).await;
    let p = process(&pool);
    let mut ids = Vec::new();
    for conv_ref in ["c-orphan", "c-live", "c-young"] {
        let id = seed_plain_inbound(&pool, "chan-sweep", conv_ref, user).await;
        // This process owns it, with a fresh lease: only the sweep can settle it.
        abandon(&pool, id, p.id(), 50).await;
        ids.push(id);
    }
    let [orphan, live, young] = [ids[0], ids[1], ids[2]];
    sqlx::query("UPDATE turn SET started_at = now() - interval '5 minutes' WHERE id = ANY($1)")
        .bind(vec![orphan, live])
        .execute(&pool)
        .await
        .unwrap();
    let _slot = held_slot(
        &p,
        SlotKey::new("chan-sweep", "c-live"),
        &live.to_string(),
        user,
    );
    let rec = p.recovery(3, 3600);

    // First sighting: nothing is ended (a turn that is just starting or ending must not be caught).
    recover_pass(&rec).await.unwrap();
    assert_eq!(row(&pool, orphan).await.state, TurnState::Running);
    // Second consecutive pass: the orphan (a normal turn whose end write was lost) ends `interrupted` and is NOT sent a coded End: its
    // own End already went out live.
    let counts = recover_pass(&rec).await.unwrap();
    assert_eq!(counts.interrupted, 1, "{counts:?}");
    let r = until_ended(&pool, orphan).await;
    assert_eq!(r.end_reason, Some(EndReason::Interrupted), "{r:?}");
    assert!(r.end_routed_at.is_none(), "no End was sent: {r:?}");
    recover_pass(&rec).await.unwrap();
    assert_eq!(row(&pool, live).await.state, TurnState::Running);
    assert_eq!(
        row(&pool, young).await.state,
        TurnState::Running,
        "started less than a lease ago"
    );
}

/// A startup pass claims in batches: more rows than one batch are all settled.
#[tokio::test]
async fn startup_settles_more_rows_than_one_claim_batch() {
    let _m = METRICS.lock().await;
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-batch", "none").await;
    let user = insert_active_user(&pool).await;
    let conv = conversation_of(&pool, "chan-batch", "c1", user).await;
    let n = (kubeclaw_coordinator::turn::recovery::CLAIM_BATCH * 2 + 20) as usize;
    let mut ids = Vec::new();
    for i in 0..n {
        ids.push(
            seed_running_row(
                &pool,
                TurnKind::TaskResult,
                "chan-batch",
                "c1",
                user,
                conv,
                format!("task-{i}"),
                None,
            )
            .await,
        );
    }
    let p = process(&pool);
    let counts = p.startup(3).await;
    assert_eq!(counts.interrupted, n as u64, "{counts:?}");
    let ended: i64 =
        sqlx::query_scalar("SELECT count(*) FROM turn WHERE id = ANY($1) AND state = 'ended'")
            .bind(&ids)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(ended, n as i64);
}

// ---------- review fixes: sweep End, startup hold, sweep listing, batches ----------

/// The sweep sends the coded End only for a row recovery took over (`resume_count > 0`: its run never started); an orphan that is a
/// normal turn whose end write was lost is ended and healed only. On an `acks` instance the second would also store a second End row.
#[tokio::test]
async fn the_orphan_sweep_sends_the_coded_end_only_for_a_taken_over_row_and_still_heals_the_other()
{
    let _m = METRICS.lock().await;
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-sweep-end", "none").await;
    let user = insert_active_user(&pool).await;
    let p = process(&pool);
    p.registry.set_instance_acks("chan-sweep-end", true);
    let (plain, conv, _) = seed_inbound(&pool, "chan-sweep-end", "c-plain", user, |i| {
        inbound_patch(i, None, 0)
    })
    .await;
    let taken = seed_plain_inbound(&pool, "chan-sweep-end", "c-taken", user).await;
    for id in [plain, taken] {
        abandon(&pool, id, p.id(), 50).await;
    }
    sqlx::query("UPDATE turn SET resume_count = 1 WHERE id = $1")
        .bind(taken)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE turn SET started_at = now() - interval '5 minutes' WHERE id = ANY($1)")
        .bind(vec![plain, taken])
        .execute(&pool)
        .await
        .unwrap();
    // The plain orphan's history ends in a dangling call: the heal still runs for it.
    kubeclaw_store::conversation::append_message(
        &pool,
        conv,
        "assistant",
        &json!([{"type": "tool_use", "id": "tu-1", "name": "mail__send", "input": {}}]),
        None,
    )
    .await
    .unwrap();
    let rec = p.recovery(3, 3600);
    recover_pass(&rec).await.unwrap();
    let counts = recover_pass(&rec).await.unwrap();
    assert_eq!(counts.interrupted, 2, "{counts:?}");
    for id in [plain, taken] {
        let r = until_ended(&pool, id).await;
        assert_eq!(r.end_reason, Some(EndReason::Interrupted), "{r:?}");
    }
    assert!(row(&pool, plain).await.end_routed_at.is_none());
    assert!(row(&pool, taken).await.end_routed_at.is_some());
    for (id, stored) in [(plain, false), (taken, true)] {
        let found = kubeclaw_store::channel_outbound::exists_for_turn(
            &pool,
            "chan-sweep-end",
            &id.to_string(),
        )
        .await
        .unwrap();
        assert_eq!(found, stored, "stored End of {id}");
    }
    let results: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM message WHERE conversation_id = $1 AND role = 'tool'",
    )
    .bind(conv.0)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(results, 1, "the plain orphan's dangling call was healed");
}

/// The periodic pass does nothing until the startup pass has returned: with the startup stuck in its claim, a foreign running row is
/// not claimed (and ended `interrupted`) by it; after the startup returns the pass runs.
#[tokio::test]
async fn the_periodic_pass_waits_for_the_startup_pass() {
    let _m = METRICS.lock().await;
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-hold", "none").await;
    let user = insert_active_user(&pool).await;
    let resumable = seed_plain_inbound(&pool, "chan-hold", "c1", user).await;
    let p = process(&pool);
    let rec = p.recovery(3, 3600).await_startup();
    // The startup's claim blocks on this table lock.
    let mut lock = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE turn IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();
    let startup = {
        let rec = rec.clone();
        tokio::spawn(async move {
            recover_startup(&rec, Phase1Gate::new().signal())
                .await
                .unwrap()
        })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!startup.is_finished(), "the startup is held in its claim");
    let counts = tokio::time::timeout(Duration::from_secs(5), recover_pass(&rec))
        .await
        .expect("a held periodic pass returns at once")
        .unwrap();
    assert_eq!(counts, RecoveryCounts::default());
    lock.rollback().await.unwrap();
    startup.await.unwrap();
    // The startup resumed the row (it did not end it interrupted).
    let r = row(&pool, resumable).await;
    assert_eq!(r.resume_count, 1, "{r:?}");
    // Now the periodic pass runs: a lapsed foreign row is settled.
    let conv = conversation_of(&pool, "chan-hold", "c2", user).await;
    let late = seed_running_row(
        &pool,
        TurnKind::TaskResult,
        "chan-hold",
        "c2",
        user,
        conv,
        "task-late".into(),
        None,
    )
    .await;
    let counts = recover_pass(&rec).await.unwrap();
    assert_eq!(counts.interrupted, 1, "{counts:?}");
    assert_eq!(
        until_ended(&pool, late).await.end_reason,
        Some(EndReason::Interrupted)
    );
}

/// The sweep's listing leaves the live turns out in SQL: more live old rows than the listing limit cannot hide an orphan.
#[tokio::test]
async fn the_orphan_sweep_finds_an_orphan_behind_more_live_rows_than_its_limit() {
    use kubeclaw_coordinator::turn::recovery::CLAIM_LIMIT;
    let _m = METRICS.lock().await;
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-crowd", "none").await;
    let user = insert_active_user(&pool).await;
    let conv = conversation_of(&pool, "chan-crowd", "c0", user).await;
    let p = process(&pool);
    let mut guards = Vec::new();
    for i in 0..=(CLAIM_LIMIT as usize) {
        let conv_ref = format!("live-{i}");
        let id = seed_running_row(
            &pool,
            TurnKind::TaskResult,
            "chan-crowd",
            &conv_ref,
            user,
            conv,
            format!("task-{i}"),
            None,
        )
        .await;
        abandon(&pool, id, p.id(), 50).await;
        guards.push(held_slot(
            &p,
            SlotKey::new("chan-crowd", &conv_ref),
            &id.to_string(),
            user,
        ));
    }
    // Inserted last, so it sorts behind every live row.
    let orphan = seed_running_row(
        &pool,
        TurnKind::TaskResult,
        "chan-crowd",
        "orphan",
        user,
        conv,
        "task-orphan".into(),
        None,
    )
    .await;
    abandon(&pool, orphan, p.id(), 50).await;
    sqlx::query(
        "UPDATE turn SET started_at = now() - interval '5 minutes' WHERE owner_instance = $1",
    )
    .bind(p.id())
    .execute(&pool)
    .await
    .unwrap();
    let rec = p.recovery(3, 3600);
    recover_pass(&rec).await.unwrap();
    let counts = recover_pass(&rec).await.unwrap();
    assert_eq!(counts.interrupted, 1, "{counts:?}");
    assert_eq!(
        until_ended(&pool, orphan).await.end_reason,
        Some(EndReason::Interrupted)
    );
    let running: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM turn WHERE owner_instance = $1 AND state = 'running'",
    )
    .bind(p.id())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(running, CLAIM_LIMIT + 1, "every live row is left alone");
    drop(guards);
}

/// The sweep re-checks liveness right before its write: a turn that takes the row between the listing and the write wins.
#[tokio::test]
async fn the_orphan_sweep_does_not_end_a_row_that_became_live_after_the_listing() {
    let _m = METRICS.lock().await;
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-race", "none").await;
    let user = insert_active_user(&pool).await;
    let id = seed_plain_inbound(&pool, "chan-race", "c1", user).await;
    let p = process(&pool);
    abandon(&pool, id, p.id(), 50).await;
    sqlx::query("UPDATE turn SET started_at = now() - interval '5 minutes' WHERE id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    let held = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut rec = p.recovery(3, 3600);
    {
        let (control, held) = (p.deps.turn_control.clone(), held.clone());
        rec.sweep_hook = Some(Arc::new(move || {
            let guard = control
                .try_start(
                    SlotKey::new("chan-race", "c1"),
                    kubeclaw_coordinator::turn::control::Admission {
                        turn_id: id.to_string(),
                        owner: kubeclaw_coordinator::turn::control::Owner::new(
                            kubeclaw_store::PrincipalId(user),
                            "",
                        ),
                        idempotency_key: None,
                    },
                )
                .expect("idle key");
            held.lock().unwrap().push(guard);
        }));
    }
    recover_pass(&rec).await.unwrap();
    // Confirmed at the second pass; the hook makes the turn live between its listing and the write.
    let counts = recover_pass(&rec).await.unwrap();
    assert_eq!(counts, RecoveryCounts::default());
    assert_eq!(held.lock().unwrap().len(), 1, "the hook ran");
    assert_eq!(row(&pool, id).await.state, TurnState::Running);
}

/// A row whose settle write fails is rolled back alone: the rows behind it (also in later batches) settle, and the failed one is not
/// claimed again by a later batch of the same pass (a sequence counts the attempts: it survives the rollback).
#[tokio::test]
async fn a_row_whose_settle_fails_is_skipped_by_the_later_batches_of_the_pass_and_the_rest_settle()
{
    use kubeclaw_coordinator::turn::recovery::CLAIM_BATCH;
    let _m = METRICS.lock().await;
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-sp", "none").await;
    let user = insert_active_user(&pool).await;
    let conv = conversation_of(&pool, "chan-sp", "c1", user).await;
    let n = (CLAIM_BATCH + 10) as usize;
    let mut ids = Vec::new();
    for i in 0..n {
        ids.push(
            seed_running_row(
                &pool,
                TurnKind::TaskResult,
                "chan-sp",
                "c1",
                user,
                conv,
                format!("task-{i}"),
                None,
            )
            .await,
        );
    }
    // The oldest row (first of the first batch) fails.
    let bad = ids[0];
    sqlx::raw_sql(&format!(
        "CREATE SEQUENCE settle_attempts; \
         CREATE FUNCTION fail_one() RETURNS trigger LANGUAGE plpgsql AS $$ \
         BEGIN IF NEW.id = '{bad}' THEN PERFORM nextval('settle_attempts'); RAISE EXCEPTION 'forced failure'; END IF; RETURN NEW; END $$; \
         CREATE TRIGGER fail_one BEFORE UPDATE ON turn FOR EACH ROW EXECUTE FUNCTION fail_one();"
    ))
    .execute(&pool)
    .await
    .unwrap();
    let p = process(&pool);
    let mut rec = p.recovery(3, 3600);
    rec.retry_base = Duration::from_millis(5);
    let counts = recover_startup(&rec, Phase1Gate::new().signal())
        .await
        .unwrap();
    assert_eq!(counts.interrupted, (n - 1) as u64, "{counts:?}");
    let (attempts, called): (i64, bool) =
        sqlx::query_as("SELECT last_value, is_called FROM settle_attempts")
            .fetch_one(&pool)
            .await
            .unwrap();
    // Once per claim attempt (never by a later batch of the same attempt); the startup pass makes its claim again
    // `STARTUP_CLAIM_RETRIES` times for a row it left (S3-2).
    let tries = 1 + i64::from(kubeclaw_coordinator::turn::recovery::STARTUP_CLAIM_RETRIES);
    assert_eq!(
        (attempts, called),
        (tries, true),
        "tried once per claim attempt"
    );
    let ended: i64 =
        sqlx::query_scalar("SELECT count(*) FROM turn WHERE id = ANY($1) AND state = 'ended'")
            .bind(&ids[1..])
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(ended, (n - 1) as i64);
    let r = row(&pool, bad).await;
    assert_eq!(r.state, TurnState::Running, "{r:?}");
    assert_ne!(r.owner_instance, p.id(), "{r:?}");
    // Once the failure is over, the next pass settles it.
    sqlx::raw_sql("DROP TRIGGER fail_one ON turn")
        .execute(&pool)
        .await
        .unwrap();
    recover_pass(&p.recovery(3, 3600)).await.unwrap();
    assert_eq!(
        until_ended(&pool, bad).await.end_reason,
        Some(EndReason::Interrupted)
    );
}

/// More queued rows than one claim batch, over several keys with keys spanning the batch boundary: every row is admitted, and each key's
/// rows start in `created_at` order.
#[tokio::test]
async fn queued_rows_over_several_batches_are_all_admitted_in_per_key_order() {
    use kubeclaw_coordinator::turn::recovery::CLAIM_BATCH;
    let _m = METRICS.lock().await;
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-fifo", "none").await;
    let user = insert_active_user(&pool).await;
    let hash = kubeclaw_store::registry::hash_credential(CRED);
    let keys = 8usize;
    let per_key = 7usize; // 56 rows > one batch of 50; interleaved, so every key spans both batches
    assert!((keys * per_key) as i64 > CLAIM_BATCH);
    let mut by_key: Vec<Vec<Uuid>> = vec![Vec::new(); keys];
    for round in 0..per_key {
        for (k, ids) in by_key.iter_mut().enumerate() {
            let id = Uuid::new_v4();
            let dead = Uuid::new_v4();
            let payload = InboundTurnPayload {
                owner_principal: user,
                owner_anon_subject: None,
                principal: user,
                idem: Some(format!("dedupe-{k}-{round}")),
                text: format!("message {k}-{round}"),
                attachments: vec![],
                weak_sender: None,
                direct: false,
                native_identity: "alice-native".into(),
                conversation_kind: 0,
                native_message_id: format!("native-{k}-{round}"),
                claim: true,
                verified_hash: hash.clone(),
            };
            let new = inbound_row(dead, id, "chan-fifo", &format!("key-{k}"), user, &payload);
            let mut tx = pool.begin().await.unwrap();
            turn_store::admit_inbound_turn(
                &mut tx,
                "chan-fifo",
                payload.idem.as_deref(),
                &new,
                false,
            )
            .await
            .unwrap();
            tx.commit().await.unwrap();
            abandon(&pool, id, dead, -10).await;
            ids.push(id);
        }
    }
    let script = (0..keys * per_key)
        .map(|i| {
            vec![
                StreamEvent::TextDelta(format!("reply {i}")),
                StreamEvent::End {
                    stop_reason: "end_turn".into(),
                },
            ]
        })
        .collect();
    let p = process_with_llm(&pool, Arc::new(FakeLlm::scripted(script)));
    let counts = recover_pass(&p.recovery(3, 3600)).await.unwrap();
    assert_eq!(counts.resumed, (keys * per_key) as u64, "{counts:?}");
    for (k, ids) in by_key.iter().enumerate() {
        let mut started = Vec::new();
        for id in ids {
            let r = until_ended(&pool, *id).await;
            assert_eq!(r.end_reason, Some(EndReason::Completed), "key {k}: {r:?}");
            started.push(r.started_at.expect("started"));
        }
        assert!(
            started.windows(2).all(|w| w[0] < w[1]),
            "key {k} started out of order: {started:?}"
        );
    }
}

// ---------- scenario review SR5 (docs/specs/2026-12-03-v2-scenario-review-fixes.md) ----------

/// An adapter session attached to `instance`: the frames the coordinator sends it.
fn attach_frames(
    p: &Proc,
    instance: &str,
) -> tokio::sync::mpsc::Receiver<Result<kubeclaw_proto::channel::CoordinatorMsg, tonic::Status>> {
    let (tx, rx) = tokio::sync::mpsc::channel(64);
    p.registry
        .attach(instance.to_string(), Default::default(), tx, "h".into());
    rx
}

/// The `(turn id, error code, error message)` of every End waiting on `rx`.
fn ends_on(
    rx: &mut tokio::sync::mpsc::Receiver<
        Result<kubeclaw_proto::channel::CoordinatorMsg, tonic::Status>,
    >,
) -> Vec<(String, String, String)> {
    use kubeclaw_proto::channel::coordinator_msg::Payload;
    let mut out = Vec::new();
    while let Ok(m) = rx.try_recv() {
        if let Some(Payload::OutboundEnd(e)) = m.unwrap().payload {
            let (code, message) = e.error.map(|x| (x.code, x.message)).unwrap_or_default();
            out.push((e.turn_id, code, message));
        }
    }
    out
}

/// S3-2: a failed claim transaction is retried with backoff before the startup pass gives up; the row is taken over by the retry.
#[tokio::test]
async fn the_startup_claim_is_retried_after_a_transient_failure_and_the_row_is_still_resumed() {
    let _m = METRICS.lock().await;
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-retry", "none").await;
    let user = insert_active_user(&pool).await;
    let id = seed_plain_inbound(&pool, "chan-retry", "c1", user).await;
    let p = process(&pool);
    let calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let mut rec = p.recovery(3, 3600);
    rec.retry_base = Duration::from_millis(5);
    let seen = calls.clone();
    // The first two claim transactions fail (a database that is still warming up), the third works.
    rec.claim_fault = Some(Arc::new(move || {
        seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 2
    }));
    recover_startup(&rec, Phase1Gate::new().signal())
        .await
        .expect("a transient claim failure is retried, not returned");
    assert!(calls.load(std::sync::atomic::Ordering::SeqCst) >= 3);
    assert_taken_over(&p, id).await;
    until_ended(&pool, id).await;

    // Every attempt failing: the pass returns the error and the row is left untouched (the next periodic pass claims and resumes it).
    let other = seed_plain_inbound(&pool, "chan-retry", "c2", user).await;
    let mut rec = p.recovery(3, 3600);
    rec.retry_base = Duration::from_millis(5);
    rec.claim_fault = Some(Arc::new(|| true));
    assert!(recover_startup(&rec, Phase1Gate::new().signal())
        .await
        .is_err());
    let r = row(&pool, other).await;
    assert_eq!((r.state, r.resume_count), (TurnState::Running, 0), "{r:?}");
}

/// S3-2: a failed fact read says nothing about the row. It stays `running` under its dead owner (never ended `interrupted`), and a later
/// pass resumes it.
#[tokio::test]
async fn a_fact_read_error_leaves_the_row_for_a_later_pass_instead_of_ending_it() {
    let _m = METRICS.lock().await;
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-facts", "none").await;
    let user = insert_active_user(&pool).await;
    let id = seed_plain_inbound(&pool, "chan-facts", "c1", user).await;
    let p = process(&pool);
    sqlx::query("ALTER TABLE authz_audit RENAME TO authz_audit_away")
        .execute(&pool)
        .await
        .unwrap();
    let mut rec = p.recovery(3, 3600);
    rec.retry_base = Duration::from_millis(5);
    recover_startup(&rec, Phase1Gate::new().signal())
        .await
        .expect("a row-level read failure is not a pass failure");
    let r = row(&pool, id).await;
    assert_eq!(
        (r.state, r.resume_count, r.end_reason),
        (TurnState::Running, 0, None),
        "left as it was: {r:?}"
    );
    assert_ne!(r.owner_instance, p.id());
    sqlx::query("ALTER TABLE authz_audit_away RENAME TO authz_audit")
        .execute(&pool)
        .await
        .unwrap();
    recover_startup(&p.recovery(3, 3600), Phase1Gate::new().signal())
        .await
        .unwrap();
    assert_taken_over(&p, id).await;
}

/// S3-3: a panic in a resumed turn ends the row `failed` and sends the generic error End the adapter's open Start is waiting for.
#[tokio::test]
async fn a_panic_in_a_resumed_turn_ends_the_row_failed_and_sends_the_generic_error_end() {
    let _m = METRICS.lock().await;
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-panic", "none").await;
    let user = insert_active_user(&pool).await;
    let id = seed_plain_inbound(&pool, "chan-panic", "c1", user).await;
    let p = process(&pool);
    let mut rx = attach_frames(&p, "chan-panic");
    let mut rec = p.recovery(3, 3600);
    let sink = p.sink.clone();
    // The turn was bound by the body before it panicked; the hook binds it the same way.
    rec.resume_fault = Some(Arc::new(move || {
        kubeclaw_coordinator::turn::OutboundSink::bind_turn(&*sink, &id.to_string(), "chan-panic");
        panic!("injected panic in a resumed turn");
    }));
    recover_startup(&rec, Phase1Gate::new().signal())
        .await
        .unwrap();
    let r = until_ended(&pool, id).await;
    assert_eq!(r.end_reason, Some(EndReason::Failed), "{r:?}");
    let mut ends = Vec::new();
    for _ in 0..100 {
        ends.extend(ends_on(&mut rx));
        if !ends.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        ends,
        vec![(
            id.to_string(),
            "turn_error".to_string(),
            "internal error".to_string()
        )],
        "the generic error End, the same text as a live inbound panic"
    );
}

/// S3-4: a `running` row whose End was already routed (`end_routed_at`, or a stored `channel_outbound` row) that recovery cannot resume
/// ends `completed` and no coded `coordinator_restarted` End follows the reply the user has.
#[tokio::test]
async fn a_non_resumable_row_whose_end_was_already_routed_ends_completed_and_sends_nothing() {
    let _m = METRICS.lock().await;
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-routed", "none").await;
    let user = insert_active_user(&pool).await;
    let routed = seed_plain_inbound(&pool, "chan-routed", "c-routed", user).await;
    let stored = seed_plain_inbound(&pool, "chan-routed", "c-stored", user).await;
    let plain = seed_plain_inbound(&pool, "chan-routed", "c-plain", user).await;
    assert!(
        turn_store::set_end_routed(&pool, &row_fence(&pool, routed).await)
            .await
            .unwrap()
    );
    kubeclaw_store::channel_outbound::enqueue(
        &pool,
        "chan-routed",
        &stored.to_string(),
        "c-stored",
        b"end-frame",
    )
    .await
    .unwrap();
    let p = process(&pool);
    let mut rx = attach_frames(&p, "chan-routed");
    // Resume off (KUBECLAW_TURN_MAX_RESUMES=0): no row is resumable.
    let counts = recover_startup(&p.recovery(0, 3600), Phase1Gate::new().signal())
        .await
        .unwrap();
    for id in [routed, stored] {
        let r = until_ended(&pool, id).await;
        assert_eq!(r.end_reason, Some(EndReason::Completed), "{r:?}");
    }
    let r = until_ended(&pool, plain).await;
    assert_eq!(
        r.end_reason,
        Some(EndReason::Interrupted),
        "positive control: a row with no routed End: {r:?}"
    );
    assert_eq!(counts.interrupted, 1, "{counts:?}");
    let ends = ends_on(&mut rx);
    assert_eq!(
        ends.len(),
        1,
        "only the control row gets the coded End: {ends:?}"
    );
    assert_eq!(
        (ends[0].0.as_str(), ends[0].1.as_str()),
        (plain.to_string().as_str(), "coordinator_restarted")
    );
}

/// S3-6: while the process drains, a turn that ends with a REFUSAL (here a disabled principal) ends its row `failed` like outside the
/// drain; the next process would only refuse again and answer a second time. (A non-refusal failure keeps the row `running`:
/// `a_failing_scheduled_turn_ends_failed_but_stays_running_during_the_drain`.)
#[tokio::test]
async fn a_refusal_during_the_drain_ends_the_row_failed() {
    let (pool, _g) = test_pool().await;
    let (principal, channel, _schedule) = common::due_schedule_fixture(&pool).await;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(principal.0)
        .execute(&pool)
        .await
        .unwrap();
    let p1 = process_with_llm(&pool, text_reply("never asked"));
    let _frames = attach_frames(&p1, &channel);
    let ctx = common::turn_ctx(&pool, principal, &channel, "drain-refusal").await;
    let id = Uuid::parse_str(&ctx.turn_id.0).unwrap();
    let new = running_row(
        p1.id(),
        TurnKind::Inbound,
        id,
        &channel,
        &ctx.conversation_ref,
        principal.0,
        ctx.conversation.0,
        "x".into(),
    );
    let mut conn = pool.acquire().await.unwrap();
    turn_store::insert_running(&mut conn, &new).await.unwrap();
    drop(conn);
    kubeclaw_coordinator::turn::OutboundSink::bind_turn(&*p1.sink, &ctx.turn_id.0, &channel);
    p1.deps.turn_control.shutdown();
    kubeclaw_coordinator::turn::run_turn(&p1.deps, ctx, Some("hello".into()), vec![])
        .await
        .unwrap();
    let r = until_ended(&pool, id).await;
    assert_eq!(
        r.end_reason,
        Some(EndReason::Failed),
        "a refusal is final even while draining: {r:?}"
    );
}

/// The fence of a row as it stands.
async fn row_fence(pool: &sqlx::PgPool, id: uuid::Uuid) -> kubeclaw_store::fence::Fence {
    kubeclaw_store::fence::Fence::of(&turn_store::get(pool, id).await.unwrap().unwrap())
}

/// HA-D2: a takeover that waits behind a row lock gives up after the claim transaction's `lock_timeout`. The savepoint of that row rolls
/// back and the row is left for the next pass; the rows behind it are still settled, and the pass returns within a few seconds. The
/// lock is made real by a trigger that makes the takeover of one row wait for a lock another connection holds `FOR SHARE` (a frozen
/// writer's fence). A row that connection holds itself is skipped by the claim (`SKIP LOCKED`) and stays untouched.
#[tokio::test]
async fn a_takeover_that_waits_on_a_row_lock_times_out_and_leaves_the_row_while_the_others_settle()
{
    let _m = METRICS.lock().await;
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-lt", "none").await;
    let user = insert_active_user(&pool).await;
    let conv = conversation_of(&pool, "chan-lt", "c1", user).await;
    let mut ids = Vec::new();
    for i in 0..3 {
        ids.push(
            seed_running_row(
                &pool,
                TurnKind::TaskResult,
                "chan-lt",
                "c1",
                user,
                conv,
                format!("task-{i}"),
                None,
            )
            .await,
        );
    }
    let (stuck, frozen, fine) = (ids[0], ids[1], ids[2]);
    // Taking `stuck` over needs a lock on `frozen`, which another connection holds `FOR SHARE`.
    sqlx::raw_sql(&format!(
        "CREATE FUNCTION wait_on_frozen() RETURNS trigger LANGUAGE plpgsql AS $$ \
         BEGIN IF OLD.id = '{stuck}' THEN PERFORM 1 FROM turn WHERE id = '{frozen}' FOR UPDATE; END IF; RETURN NEW; END $$; \
         CREATE TRIGGER wait_on_frozen BEFORE UPDATE ON turn FOR EACH ROW EXECUTE FUNCTION wait_on_frozen();"
    ))
    .execute(&pool)
    .await
    .unwrap();
    let mut writer = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM turn WHERE id = $1 FOR SHARE")
        .bind(frozen)
        .fetch_one(&mut *writer)
        .await
        .unwrap();
    let p = process(&pool);
    let rec = p.recovery(3, 3600);
    let t0 = std::time::Instant::now();
    let counts = recover_pass(&rec).await.unwrap();
    let took = t0.elapsed();
    assert!(
        took < Duration::from_secs(4),
        "the pass is bounded: {took:?}"
    );
    assert!(
        took >= Duration::from_millis(1500),
        "the takeover did wait for the lock: {took:?}"
    );
    assert_eq!(
        counts.interrupted, 1,
        "only the free row settled: {counts:?}"
    );
    assert_eq!(
        until_ended(&pool, fine).await.end_reason,
        Some(EndReason::Interrupted)
    );
    for id in [stuck, frozen] {
        let r = row(&pool, id).await;
        assert_eq!(r.state, TurnState::Running, "{r:?}");
        assert_ne!(r.owner_instance, p.id(), "left unclaimed: {r:?}");
        assert_eq!(r.execution, 0, "{r:?}");
    }
    // The writer lets go and the trigger is gone: the next pass settles both.
    writer.rollback().await.unwrap();
    sqlx::raw_sql("DROP TRIGGER wait_on_frozen ON turn")
        .execute(&pool)
        .await
        .unwrap();
    recover_pass(&rec).await.unwrap();
    until_ended(&pool, stuck).await;
    until_ended(&pool, frozen).await;
}

/// HA-D2: an orphan of this process that stopped itself (`LeaseLost`, database unreachable at the time) is ended by the sweep WITH a
/// coded End; an ordinary orphan still gets none.
#[tokio::test]
async fn the_orphan_sweep_sends_an_end_for_a_locally_fenced_orphan_only() {
    let _m = METRICS.lock().await;
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-lf", "none").await;
    let user = insert_active_user(&pool).await;
    let p = process(&pool);
    let mut ids = Vec::new();
    for conv_ref in ["c-fenced", "c-plain"] {
        let id = seed_plain_inbound(&pool, "chan-lf", conv_ref, user).await;
        abandon(&pool, id, p.id(), 50).await;
        ids.push(id);
    }
    sqlx::query("UPDATE turn SET started_at = now() - interval '5 minutes' WHERE id = ANY($1)")
        .bind(ids.clone())
        .execute(&pool)
        .await
        .unwrap();
    let (fenced, plain) = (ids[0], ids[1]);
    p.deps.live_turns.note_locally_fenced(&fenced.to_string());
    let rec = p.recovery(3, 3600);
    recover_pass(&rec).await.unwrap();
    let counts = recover_pass(&rec).await.unwrap();
    assert_eq!(counts.interrupted, 2, "{counts:?}");
    let r = until_ended(&pool, fenced).await;
    assert_eq!(r.end_reason, Some(EndReason::Interrupted), "{r:?}");
    until_row(&pool, fenced, "End routed", |r| r.end_routed_at.is_some()).await;
    let r = until_ended(&pool, plain).await;
    assert!(
        r.end_routed_at.is_none(),
        "an ordinary orphan gets no End: {r:?}"
    );
    assert!(
        !p.deps.live_turns.is_locally_fenced(&fenced.to_string()),
        "the note is consumed"
    );
}

// ---------- version-aware claiming (HA-D6) ----------

/// Registers a peer row with `binary` (schema 110), ready or not, started `age_secs` ago.
async fn versioned_peer(pool: &PgPool, binary: &str, ready: bool, age_secs: i64) -> Uuid {
    let id = Uuid::new_v4();
    register_row(pool, id).await;
    sqlx::query(
        "UPDATE coordinator_instance SET binary_version = $2, started_at = now() - make_interval(secs => $3::float8), \
         ready_since = CASE WHEN $4 THEN now() ELSE NULL END WHERE id = $1",
    )
    .bind(id)
    .bind(binary)
    .bind(age_secs as f64)
    .bind(ready)
    .execute(pool)
    .await
    .unwrap();
    id
}

/// A recovery of the process `p` whose version is `0.1.0` (schema 110) with the gate on.
fn gated(p: &Proc) -> Recovery {
    p.recovery(3, 3600).with_claims(ClaimPolicy {
        gate: Some(Arc::new(VersionGate::new(ReplicaVersion {
            id: p.id(),
            schema: 110,
            binary: "0.1.0".into(),
        }))),
        ..ClaimPolicy::local()
    })
}

async fn assert_left_alone(pool: &PgPool, id: Uuid, execution: i32) {
    let r = row(pool, id).await;
    assert_eq!(
        (r.state, r.resume_count, r.execution),
        (TurnState::Running, 0, execution),
        "{r:?}"
    );
}

#[tokio::test]
async fn an_older_replica_with_a_newer_ready_peer_leaves_dead_owner_running_rows_and_still_recovers_queued_ones(
) {
    let _m = METRICS.lock().await;
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-gate", "none").await;
    let user = insert_active_user(&pool).await;
    versioned_peer(&pool, "0.1.1", true, 3600).await;
    let running = seed_plain_inbound(&pool, "chan-gate", "c1", user).await;
    let queued = seed_queued(&pool, "chan-gate", "c2", user, 0).await;
    let e_run = row(&pool, running).await.execution;
    let p = process(&pool);
    let rec = gated(&p);
    recover_startup(&rec, Phase1Gate::new().signal())
        .await
        .unwrap();
    assert_left_alone(&pool, running, e_run).await;
    recover_pass(&rec).await.unwrap();
    assert_left_alone(&pool, running, e_run).await;
    assert_eq!(row(&pool, queued).await.owner_instance, p.id());
    until_ended(&pool, queued).await;
}

#[tokio::test]
async fn an_older_replica_claims_a_running_row_lapsed_over_60_seconds_anyway() {
    let _m = METRICS.lock().await;
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-gate2", "none").await;
    let user = insert_active_user(&pool).await;
    versioned_peer(&pool, "0.1.1", true, 3600).await;
    let held = seed_plain_inbound(&pool, "chan-gate2", "c1", user).await;
    let lapsed = seed_plain_inbound(&pool, "chan-gate2", "c2", user).await;
    let owner = row(&pool, lapsed).await.owner_instance;
    abandon(&pool, lapsed, owner, -90).await;
    let e_held = row(&pool, held).await.execution;
    let p = process(&pool);
    recover_pass(&gated(&p)).await.unwrap();
    assert_left_alone(&pool, held, e_held).await;
    assert_taken_over(&p, lapsed).await;
}

#[tokio::test]
async fn an_older_replica_claims_when_the_newer_peer_is_not_ready_and_old() {
    let _m = METRICS.lock().await;
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-gate3", "none").await;
    let user = insert_active_user(&pool).await;
    versioned_peer(&pool, "0.1.1", false, 3600).await;
    let id = seed_plain_inbound(&pool, "chan-gate3", "c1", user).await;
    let p = process(&pool);
    recover_pass(&gated(&p)).await.unwrap();
    assert_taken_over(&p, id).await;
}

#[tokio::test]
async fn an_older_replica_holds_for_a_newer_peer_still_starting() {
    let _m = METRICS.lock().await;
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-gate4", "none").await;
    let user = insert_active_user(&pool).await;
    versioned_peer(&pool, "0.1.1", false, 5).await;
    let id = seed_plain_inbound(&pool, "chan-gate4", "c1", user).await;
    let e = row(&pool, id).await.execution;
    let p = process(&pool);
    recover_pass(&gated(&p)).await.unwrap();
    assert_left_alone(&pool, id, e).await;
}

#[tokio::test]
async fn a_single_mode_recovery_has_no_gate() {
    let _m = METRICS.lock().await;
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-gate5", "none").await;
    let user = insert_active_user(&pool).await;
    versioned_peer(&pool, "0.1.1", true, 3600).await;
    let id = seed_plain_inbound(&pool, "chan-gate5", "c1", user).await;
    let p = process(&pool);
    assert!(ClaimPolicy::local().gate.is_none());
    assert!(ClaimPolicy::probing(std::sync::Arc::new(
        kubeclaw_coordinator::turn::dead_owner::NoProbe
    ))
    .gate
    .is_none());
    recover_pass(&p.recovery(3, 3600)).await.unwrap();
    assert_taken_over(&p, id).await;
}

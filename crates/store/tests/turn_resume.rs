//! Turn resume store surface (docs/specs/2026-12-01-v2-turn-resume.md sections 5-8; migration 0093): the resume record, the write
//! points in the fire and input transactions, the claim-all startup claim, takeover, and the safety-net reads.

use kubeclaw_store::conversation::{
    append_user_row_for_turn, has_no_messages_before, has_user_row_after,
    load_or_create_conversation, message_state, messages_after, ConversationId, MessageState,
    NewUserRow, Role,
};
use kubeclaw_store::fence::Fence;
use kubeclaw_store::schedule::{create_schedule, resume_view, ScheduleId, Trigger};
use kubeclaw_store::turn::*;
use kubeclaw_store::PrincipalId;
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use serde_json::json;
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

const LEASE: Duration = Duration::from_secs(60);
const ME: Uuid = Uuid::from_u128(1);
const OTHER: Uuid = Uuid::from_u128(2);

struct World {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    user: Uuid,
    conv: ConversationId,
}

async fn world() -> World {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "c1", "none").await;
    let user = insert_user(&pool, "alice", None, "active").await;
    let conv = load_or_create_conversation(&pool, "c1", "room")
        .await
        .unwrap();
    World {
        pool,
        _g: g,
        user,
        conv,
    }
}

fn new_turn(w: &World, owner: Uuid, kind: TurnKind) -> NewTurn {
    let id = Uuid::new_v4();
    NewTurn {
        id,
        kind,
        channel_instance_id: "c1".into(),
        // One running row per conversation key (migration 0114).
        conversation_ref: format!("room-{id}"),
        principal_id: w.user,
        conversation_id: Some(w.conv.0),
        source_ref: None,
        payload: None,
        owner,
        lease: LEASE,
        resume: None,
        admitted_by: None,
        owner_subject: None,
    }
}

/// The fence of a row as inserted: its owner at execution 0.
fn fx(t: &NewTurn) -> Fence {
    Fence::fresh(t.id, t.owner)
}

async fn insert_running_row(w: &World, row: &NewTurn) {
    let mut conn = w.pool.acquire().await.unwrap();
    insert_running(&mut conn, row).await.unwrap();
}

async fn resume_of(w: &World, id: Uuid) -> Option<serde_json::Value> {
    get(&w.pool, id).await.unwrap().unwrap().resume
}

fn link(id: Uuid, kind: TurnKind) -> TurnLink {
    TurnLink {
        id,
        kind,
        started_via: None,
        owner: ME,
        execution: 0,
    }
}

async fn user_row(w: &World, link: Option<TurnLink>, text: &str) -> i64 {
    let content = json!(text);
    append_user_row_for_turn(
        &w.pool,
        NewUserRow {
            conversation: w.conv,
            instance: "c1",
            conversation_ref: "room",
            content: &content,
            attachment_shas: &[],
            native_identity: None,
            anonymous_inbound: false,
            sender_principal: None,
            native_message_id: None,
            retained: &[],
        },
        link,
    )
    .await
    .unwrap()
}

async fn raw_message(w: &World, role: &str, content: serde_json::Value) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO message (conversation_id, role, content) VALUES ($1, $2, $3) RETURNING id",
    )
    .bind(w.conv.0)
    .bind(role)
    .bind(content)
    .fetch_one(&w.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn migration_0093_adds_the_columns_with_their_defaults() {
    let w = world().await;
    let t = new_turn(&w, ME, TurnKind::Inbound);
    insert_running_row(&w, &t).await;
    let r = get(&w.pool, t.id).await.unwrap().unwrap();
    assert_eq!(
        (r.resume.clone(), r.resume_count, r.resume_record()),
        (None, 0, None)
    );
    let neg = sqlx::query("UPDATE turn SET resume_count = -1 WHERE id = $1")
        .bind(t.id)
        .execute(&w.pool)
        .await;
    assert!(neg.is_err(), "resume_count >= 0 is checked");
}

#[test]
fn the_resume_record_round_trips_scrubs_nul_and_rejects_unknown_versions() {
    let mut rec = ResumeRecord::pre_input(Uuid::new_v4());
    rec.phase = ResumePhase::Input;
    rec.task_ids = vec![Uuid::new_v4(), Uuid::new_v4()];
    rec.group_id = Some(Uuid::new_v4());
    rec.input_last_id = Some(42);
    rec.user_message_id = Some(41);
    rec.direct = Some(true);
    rec.conversation_kind = Some(2);
    rec.native_identity = Some("a\0b".into());
    rec.native_message_id = Some("m1".into());
    rec.owner_anon_subject = Some("anon".into());
    rec.weak_sender = Some("weak".into());
    rec.started_via = Some("capability:x".into());
    let v = rec.to_value();
    assert_eq!(v["phase"], "input");
    assert_eq!(v["v"], 1);
    assert_eq!(v["native_identity"], "ab", "NUL removed like the payload");
    let back = ResumeRecord::from_value(&v).unwrap();
    rec.native_identity = Some("ab".into());
    assert_eq!(back, rec);
    // The minimal record carries only what is set.
    let pre = ResumeRecord::pre_input(Uuid::nil()).to_value();
    assert_eq!(
        pre.as_object().unwrap().len(),
        3,
        "v, phase, schedule_id: {pre}"
    );
    assert_eq!(pre["phase"], "pre_input");
    // Unknown version, unknown phase, wrong shape: not resumable.
    assert!(ResumeRecord::from_value(&json!({"v": 2, "phase": "input"})).is_none());
    assert!(ResumeRecord::from_value(&json!({"v": 1, "phase": "later"})).is_none());
    assert!(ResumeRecord::from_value(&json!("x")).is_none());
}

#[tokio::test]
async fn new_turn_resume_is_written_by_the_insert() {
    let w = world().await;
    let mut t = new_turn(&w, ME, TurnKind::Scheduled);
    let sid = Uuid::new_v4();
    t.resume = Some(ResumeRecord::pre_input(sid));
    insert_running_row(&w, &t).await;
    let r = get(&w.pool, t.id).await.unwrap().unwrap();
    assert_eq!(r.resume_record(), Some(ResumeRecord::pre_input(sid)));
}

#[tokio::test]
async fn merge_resume_merges_ignores_a_missing_row_and_an_ended_row() {
    let w = world().await;
    let mut t = new_turn(&w, ME, TurnKind::Scheduled);
    t.resume = Some(ResumeRecord::pre_input(Uuid::nil()));
    insert_running_row(&w, &t).await;
    let patch = ResumePatch {
        phase: Some(ResumePhase::Input),
        input_last_id: Some(7),
        ..Default::default()
    };
    assert!(merge_resume(&w.pool, &fx(&t), &patch).await.unwrap());
    let rec = get(&w.pool, t.id)
        .await
        .unwrap()
        .unwrap()
        .resume_record()
        .unwrap();
    assert_eq!(
        (rec.phase, rec.input_last_id, rec.schedule_id),
        (ResumePhase::Input, Some(7), Some(Uuid::nil())),
        "merged, schedule_id kept"
    );
    // A NULL record starts as {"v": 1}.
    let bare = new_turn(&w, ME, TurnKind::Inbound);
    insert_running_row(&w, &bare).await;
    assert!(merge_resume(&w.pool, &fx(&bare), &patch).await.unwrap());
    assert_eq!(
        get(&w.pool, bare.id)
            .await
            .unwrap()
            .unwrap()
            .resume_record()
            .unwrap()
            .input_last_id,
        Some(7)
    );
    // No row, queued row and ended row change nothing.
    assert!(
        !merge_resume(&w.pool, &Fence::fresh(Uuid::new_v4(), ME), &patch)
            .await
            .unwrap()
    );
    let queued = new_turn(&w, ME, TurnKind::Inbound);
    let mut tx = w.pool.begin().await.unwrap();
    admit_inbound_turn(&mut tx, "c1", None, &queued, false)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert!(!merge_resume(&w.pool, &fx(&queued), &patch).await.unwrap());
    assert!(end(&w.pool, &fx(&t), EndReason::Completed).await.unwrap());
    let other = ResumePatch {
        input_last_id: Some(99),
        ..Default::default()
    };
    assert!(!merge_resume(&w.pool, &fx(&t), &other).await.unwrap());
    assert_eq!(
        get(&w.pool, t.id)
            .await
            .unwrap()
            .unwrap()
            .resume_record()
            .unwrap()
            .input_last_id,
        Some(7)
    );
}

#[tokio::test]
async fn the_fire_tx_writes_pre_input_and_the_input_commit_replaces_it_for_a_scheduled_turn() {
    let w = world().await;
    let sid = create_schedule(
        &w.pool,
        PrincipalId(w.user),
        "c1",
        "room",
        "p",
        Trigger::Cron("* * * * * *".into()),
    )
    .await
    .unwrap();
    let mut t = new_turn(&w, ME, TurnKind::Scheduled);
    t.source_ref = Some(sid.0.to_string());
    t.resume = Some(ResumeRecord::pre_input(sid.0));
    // The fire transaction: a rolled-back fire leaves nothing.
    let mut tx = w.pool.begin().await.unwrap();
    insert_running(&mut tx, &t).await.unwrap();
    tx.rollback().await.unwrap();
    assert!(get(&w.pool, t.id).await.unwrap().is_none());
    let mut tx = w.pool.begin().await.unwrap();
    insert_running(&mut tx, &t).await.unwrap();
    tx.commit().await.unwrap();
    let r = get(&w.pool, t.id)
        .await
        .unwrap()
        .unwrap()
        .resume_record()
        .unwrap();
    assert_eq!(
        (r.phase, r.schedule_id, r.input_last_id),
        (ResumePhase::PreInput, Some(sid.0), None)
    );
    // The input commit.
    let id = user_row(
        &w,
        Some(TurnLink {
            started_via: Some("capability:x".into()),
            ..link(t.id, TurnKind::Scheduled)
        }),
        "prompt",
    )
    .await;
    let r = get(&w.pool, t.id)
        .await
        .unwrap()
        .unwrap()
        .resume_record()
        .unwrap();
    assert_eq!(r.phase, ResumePhase::Input);
    assert_eq!(
        (r.input_last_id, r.user_message_id, r.schedule_id),
        (Some(id), Some(id), Some(sid.0))
    );
    assert_eq!(r.started_via.as_deref(), Some("capability:x"));
    assert_eq!(
        (r.direct, r.native_identity, r.owner_anon_subject),
        (None, None, None),
        "no inbound origin for a scheduled turn"
    );
}

#[tokio::test]
async fn append_user_row_for_turn_copies_the_inbound_origin_from_the_payload_and_nulls_it() {
    let w = world().await;
    let mut t = new_turn(&w, ME, TurnKind::Inbound);
    t.conversation_id = None;
    t.payload = Some(json!({
        "text": "secret text", "direct": true, "conversation_kind": 2, "native_identity": "id-1", "native_message_id": "nm-1",
        "owner_anon_subject": "anon-1", "weak_sender": "weak-1", "claim": false
    }));
    let mut tx = w.pool.begin().await.unwrap();
    admit_inbound_turn(&mut tx, "c1", Some("k1"), &t, true)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let id = user_row(&w, Some(link(t.id, TurnKind::Inbound)), "secret text").await;
    let r = get(&w.pool, t.id).await.unwrap().unwrap();
    assert!(
        r.payload.is_none(),
        "payload nulled in the same transaction"
    );
    let rec = r.resume_record().unwrap();
    assert_eq!(rec.phase, ResumePhase::Input);
    assert_eq!(
        (rec.input_last_id, rec.user_message_id),
        (Some(id), Some(id))
    );
    assert_eq!((rec.direct, rec.conversation_kind), (Some(true), Some(2)));
    assert_eq!(rec.native_identity.as_deref(), Some("id-1"));
    assert_eq!(rec.native_message_id.as_deref(), Some("nm-1"));
    assert_eq!(rec.owner_anon_subject.as_deref(), Some("anon-1"));
    assert_eq!(rec.weak_sender.as_deref(), Some("weak-1"));
    let raw = r.resume.unwrap().to_string();
    assert!(
        !raw.contains("secret text"),
        "the record holds no message text: {raw}"
    );
}

#[tokio::test]
async fn an_empty_native_message_id_and_missing_weak_sender_stay_absent() {
    let w = world().await;
    let mut t = new_turn(&w, ME, TurnKind::Inbound);
    t.payload = Some(
        json!({"direct": false, "conversation_kind": 1, "native_identity": "", "native_message_id": "", "owner_anon_subject": null, "weak_sender": null}),
    );
    let mut tx = w.pool.begin().await.unwrap();
    admit_inbound_turn(&mut tx, "c1", None, &t, true)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    user_row(&w, Some(link(t.id, TurnKind::Inbound)), "x").await;
    let rec = get(&w.pool, t.id)
        .await
        .unwrap()
        .unwrap()
        .resume_record()
        .unwrap();
    assert_eq!((rec.direct, rec.conversation_kind), (Some(false), Some(1)));
    assert_eq!(
        (
            rec.native_identity,
            rec.native_message_id,
            rec.owner_anon_subject,
            rec.weak_sender
        ),
        (None, None, None, None)
    );
}

#[tokio::test]
async fn a_turn_id_with_no_row_or_a_queued_row_records_nothing() {
    let w = world().await;
    user_row(&w, Some(link(Uuid::new_v4(), TurnKind::Inbound)), "x").await;
    let q = new_turn(&w, ME, TurnKind::Inbound);
    let mut tx = w.pool.begin().await.unwrap();
    admit_inbound_turn(&mut tx, "c1", None, &q, false)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    user_row(&w, Some(link(q.id, TurnKind::Inbound)), "y").await;
    assert!(resume_of(&w, q.id).await.is_none());
}

/// The claim of recovery with `dead` named a dead owner: its rows whatever their lease, never the rows of `me`.
async fn claim_dead(
    conn: &mut sqlx::PgConnection,
    me: Uuid,
    dead: Uuid,
    limit: i64,
) -> Result<Vec<TurnRow>, sqlx::Error> {
    let scope = ClaimScope {
        me,
        dead_owners: &[dead],
        hold_resumable: false,
        claimable_queued: None,
    };
    claim_recoverable_excluding(conn, &scope, limit, &[]).await
}

#[tokio::test]
async fn claiming_a_dead_owners_rows_ignores_the_lease_excludes_own_rows_and_orders_by_creation() {
    let w = world().await;
    let (a, b, own, ended) = (
        new_turn(&w, OTHER, TurnKind::TaskResult),
        new_turn(&w, OTHER, TurnKind::Scheduled),
        new_turn(&w, ME, TurnKind::TaskResult),
        new_turn(&w, OTHER, TurnKind::TaskResult),
    );
    for t in [&a, &b, &own, &ended] {
        insert_running_row(&w, t).await;
    }
    end(&w.pool, &fx(&ended), EndReason::Completed)
        .await
        .unwrap();
    let queued = new_turn(&w, OTHER, TurnKind::Inbound);
    let mut tx = w.pool.begin().await.unwrap();
    admit_inbound_turn(&mut tx, "c1", None, &queued, false)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    // Every lease is fresh: claim_lapsed finds nothing, a claim naming the owner dead finds its unfinished rows (running and queued).
    let mut tx = w.pool.begin().await.unwrap();
    assert!(claim_lapsed(&mut tx, ME, 100).await.unwrap().is_empty());
    let got: Vec<Uuid> = claim_dead(&mut tx, ME, OTHER, 100)
        .await
        .unwrap()
        .iter()
        .map(|r| r.id)
        .collect();
    assert_eq!(
        got,
        vec![a.id, b.id, queued.id],
        "creation order; own and ended rows excluded"
    );
    // SKIP LOCKED: a second claimer sees none of the locked rows.
    let mut tx2 = w.pool.begin().await.unwrap();
    assert!(claim_dead(&mut tx2, ME, OTHER, 100)
        .await
        .unwrap()
        .is_empty());
    tx2.rollback().await.unwrap();
    tx.rollback().await.unwrap();
    // The limit applies.
    let mut tx = w.pool.begin().await.unwrap();
    assert_eq!(claim_dead(&mut tx, ME, OTHER, 1).await.unwrap().len(), 1);
    tx.rollback().await.unwrap();
    // Naming ME dead from OTHER's side claims ME's rows; the claiming owner itself is never claimed.
    let mut tx = w.pool.begin().await.unwrap();
    assert_eq!(
        claim_dead(&mut tx, OTHER, ME, 100)
            .await
            .unwrap()
            .iter()
            .map(|r| r.id)
            .collect::<Vec<_>>(),
        vec![own.id]
    );
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn take_over_for_resume_increments_and_stops_at_the_bound() {
    let w = world().await;
    let t = new_turn(&w, OTHER, TurnKind::Inbound);
    insert_running_row(&w, &t).await;
    assert!(take_over_for_resume(&w.pool, t.id, ME, LEASE, 2)
        .await
        .unwrap());
    let r = get(&w.pool, t.id).await.unwrap().unwrap();
    assert_eq!(
        (r.owner_instance, r.resume_count, r.state),
        (ME, 1, TurnState::Running)
    );
    assert!(take_over_for_resume(&w.pool, t.id, OTHER, LEASE, 2)
        .await
        .unwrap());
    assert!(
        !take_over_for_resume(&w.pool, t.id, ME, LEASE, 2)
            .await
            .unwrap(),
        "resume_count 2 >= max 2"
    );
    let r = get(&w.pool, t.id).await.unwrap().unwrap();
    assert_eq!(
        (r.owner_instance, r.resume_count),
        (OTHER, 2),
        "a refused takeover changes nothing"
    );
    assert!(
        !take_over_for_resume(&w.pool, t.id, ME, LEASE, 0)
            .await
            .unwrap(),
        "max 0 never takes over"
    );
    // A queued row, an ended row and a missing row are not taken over.
    let q = new_turn(&w, OTHER, TurnKind::Inbound);
    let mut tx = w.pool.begin().await.unwrap();
    admit_inbound_turn(&mut tx, "c1", None, &q, false)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert!(!take_over_for_resume(&w.pool, q.id, ME, LEASE, 5)
        .await
        .unwrap());
    assert!(!take_over_for_resume(&w.pool, Uuid::new_v4(), ME, LEASE, 5)
        .await
        .unwrap());
    let held = Fence::of(&get(&w.pool, t.id).await.unwrap().unwrap());
    end(&w.pool, &held, EndReason::Interrupted).await.unwrap();
    assert!(!take_over_for_resume(&w.pool, t.id, ME, LEASE, 9)
        .await
        .unwrap());
}

#[tokio::test]
async fn messages_after_returns_the_raw_rows_in_order_with_the_summary_and_retraction() {
    let w = world().await;
    let input = user_row(&w, None, "q").await;
    let a = raw_message(
        &w,
        "assistant",
        json!([{"type": "tool_use", "id": "t1", "name": "x", "input": {}}]),
    )
    .await;
    let tl = raw_message(
        &w,
        "tool",
        json!([{"type": "tool_result", "tool_use_id": "t1", "content": "ok"}]),
    )
    .await;
    let fin = raw_message(&w, "assistant", json!([{"type": "text", "text": "done"}])).await;
    sqlx::query("UPDATE message SET delivered_summary = 'sum' WHERE id = $1")
        .bind(fin)
        .execute(&w.pool)
        .await
        .unwrap();
    let rows = messages_after(&w.pool, w.conv, input).await.unwrap();
    assert_eq!(
        rows.iter().map(|r| (r.id, r.role)).collect::<Vec<_>>(),
        vec![
            (a, Role::Assistant),
            (tl, Role::Tool),
            (fin, Role::Assistant)
        ]
    );
    assert_eq!(rows[2].delivered_summary.as_deref(), Some("sum"));
    assert!(rows.iter().all(|r| !r.retracted));
    assert!(messages_after(&w.pool, w.conv, fin)
        .await
        .unwrap()
        .is_empty());
    // Another conversation's rows are never returned.
    let other = load_or_create_conversation(&w.pool, "c1", "other")
        .await
        .unwrap();
    assert!(messages_after(&w.pool, other, 0).await.unwrap().is_empty());
}

#[tokio::test]
async fn the_safety_net_reads_see_a_later_user_row_a_retracted_row_and_a_first_turn() {
    let w = world().await;
    assert!(
        has_no_messages_before(&w.pool, w.conv, 1).await.unwrap(),
        "empty conversation"
    );
    let first = user_row(&w, None, "one").await;
    assert!(
        has_no_messages_before(&w.pool, w.conv, first)
            .await
            .unwrap(),
        "the input is the first row"
    );
    let asst = raw_message(&w, "assistant", json!([{"type": "text", "text": "r"}])).await;
    assert!(!has_no_messages_before(&w.pool, w.conv, asst).await.unwrap());
    // Only a USER row above the id counts.
    assert!(
        !has_user_row_after(&w.pool, w.conv, first).await.unwrap(),
        "an assistant row is not a user row"
    );
    let second = user_row(&w, None, "two").await;
    assert!(has_user_row_after(&w.pool, w.conv, first).await.unwrap());
    assert!(!has_user_row_after(&w.pool, w.conv, second).await.unwrap());
    // message_state: absent, present, retracted.
    assert_eq!(
        message_state(&w.pool, w.conv, first).await.unwrap(),
        MessageState::Present
    );
    assert_eq!(
        message_state(&w.pool, w.conv, 999_999).await.unwrap(),
        MessageState::Absent
    );
    sqlx::query("UPDATE message SET retracted_at = now() WHERE id = $1")
        .bind(first)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        message_state(&w.pool, w.conv, first).await.unwrap(),
        MessageState::Retracted
    );
    let other = load_or_create_conversation(&w.pool, "c1", "other")
        .await
        .unwrap();
    assert_eq!(
        message_state(&w.pool, other, first).await.unwrap(),
        MessageState::Absent,
        "a row of another conversation is absent"
    );
    assert!(messages_after(&w.pool, w.conv, 0)
        .await
        .unwrap()
        .iter()
        .any(|r| r.id == first && r.retracted));
}

#[tokio::test]
async fn resume_view_reports_the_schedule_state() {
    let w = world().await;
    let sid = create_schedule(
        &w.pool,
        PrincipalId(w.user),
        "c1",
        "room",
        "the prompt",
        Trigger::Cron("* * * * * *".into()),
    )
    .await
    .unwrap();
    let v = resume_view(&w.pool, sid).await.unwrap().unwrap();
    assert_eq!(
        (v.payload.as_str(), v.principal, v.channel_instance.as_str()),
        ("the prompt", PrincipalId(w.user), "c1")
    );
    assert_eq!(
        (v.cancelled_at, v.failed_reason, v.last_turn_id),
        (None, None, None)
    );
    sqlx::query("UPDATE schedule SET payload = 'edited', last_turn_id = 'tt', failed_reason = 'boom', cancelled_at = now(), cancelled_by = 'test' WHERE id = $1")
        .bind(sid.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let v = resume_view(&w.pool, sid).await.unwrap().unwrap();
    assert_eq!(
        (
            v.payload.as_str(),
            v.last_turn_id.as_deref(),
            v.failed_reason.as_deref()
        ),
        ("edited", Some("tt"), Some("boom"))
    );
    assert!(v.cancelled_at.is_some());
    assert!(resume_view(&w.pool, ScheduleId(Uuid::new_v4()))
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn restart_cancelled_approvals_are_listed_by_turn() {
    use kubeclaw_store::approval_request::{insert, restart_cancelled_for_turn, NewApproval};
    let w = world().await;
    let mk = |turn: &str, tool: &str| NewApproval {
        id: Uuid::new_v4(),
        principal: w.user,
        turn_id: turn.into(),
        channel_instance: "c1".into(),
        conversation_ref: "room".into(),
        tool: tool.into(),
        source: json!({"kind": "registry"}),
        reasons: json!([]),
        rewritten_by: None,
        arguments_sha256: format!("sha-{tool}"),
        rationale: None,
        expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
        required_resources: None,
        channel_code_hash: None,
        owner_subject: None,
    };
    let (a, b, c) = (mk("t1", "tool_a"), mk("t1", "tool_b"), mk("t2", "tool_c"));
    for x in [&a, &b, &c] {
        insert(&w.pool, x).await.unwrap();
    }
    sqlx::query("UPDATE approval_request SET state = 'cancelled', resolution = 'coordinator_restart' WHERE id = ANY($1)")
        .bind(vec![a.id, c.id])
        .execute(&w.pool)
        .await
        .unwrap();
    let got = restart_cancelled_for_turn(&w.pool, "t1").await.unwrap();
    assert_eq!(
        got.iter()
            .map(|r| (r.tool.as_str(), r.arguments_sha256.as_str()))
            .collect::<Vec<_>>(),
        vec![("tool_a", "sha-tool_a")]
    );
    assert!(restart_cancelled_for_turn(&w.pool, "nope")
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn deleting_the_conversation_cascades_the_turn_row_and_its_record() {
    let w = world().await;
    let mut t = new_turn(&w, ME, TurnKind::Scheduled);
    t.resume = Some(ResumeRecord::pre_input(Uuid::new_v4()));
    insert_running_row(&w, &t).await;
    sqlx::query("DELETE FROM conversation WHERE id = $1")
        .bind(w.conv.0)
        .execute(&w.pool)
        .await
        .unwrap();
    assert!(get(&w.pool, t.id).await.unwrap().is_none());
}

#[tokio::test]
async fn the_claims_can_leave_out_rows_and_release_for_reclaim_parks_a_row_for_claim_lapsed() {
    let w = world().await;
    let (a, b, mine) = (
        new_turn(&w, OTHER, TurnKind::TaskResult),
        new_turn(&w, OTHER, TurnKind::TaskResult),
        new_turn(&w, ME, TurnKind::TaskResult),
    );
    for t in [&a, &b, &mine] {
        insert_running_row(&w, t).await;
    }
    // The excluding forms skip the listed rows, in both claims.
    let mut tx = w.pool.begin().await.unwrap();
    let scope = ClaimScope {
        me: ME,
        dead_owners: &[OTHER],
        hold_resumable: false,
        claimable_queued: None,
    };
    let got = claim_recoverable_excluding(&mut tx, &scope, 10, &[a.id])
        .await
        .unwrap();
    assert_eq!(got.iter().map(|r| r.id).collect::<Vec<_>>(), vec![b.id]);
    tx.rollback().await.unwrap();
    release_leases(&w.pool, OTHER).await.unwrap();
    let mut tx = w.pool.begin().await.unwrap();
    let got = claim_lapsed_excluding(&mut tx, ME, 10, &[b.id])
        .await
        .unwrap();
    assert_eq!(got.iter().map(|r| r.id).collect::<Vec<_>>(), vec![a.id]);
    tx.rollback().await.unwrap();

    // Own rows are never claimed; parking one makes it claimable, and only by its holder.
    let mut tx = w.pool.begin().await.unwrap();
    assert!(!claim_lapsed(&mut tx, ME, 10)
        .await
        .unwrap()
        .iter()
        .any(|r| r.id == mine.id));
    tx.rollback().await.unwrap();
    assert!(!release_for_reclaim(&w.pool, mine.id, OTHER).await.unwrap());
    assert!(release_for_reclaim(&w.pool, mine.id, ME).await.unwrap());
    let parked = get(&w.pool, mine.id).await.unwrap().unwrap();
    assert_eq!(parked.owner_instance, NIL_OWNER);
    // Renewals of the former owner no longer touch it.
    renew_leases(&w.pool, ME, LEASE).await.unwrap();
    let mut tx = w.pool.begin().await.unwrap();
    let got = claim_lapsed(&mut tx, ME, 10).await.unwrap();
    assert!(got.iter().any(|r| r.id == mine.id), "{got:?}");
    tx.rollback().await.unwrap();
    // An ended row is not parked.
    end(&w.pool, &fx(&a), EndReason::Completed).await.unwrap();
    assert!(!release_for_reclaim(&w.pool, a.id, OTHER).await.unwrap());
}

#[tokio::test]
async fn list_running_owned_older_than_returns_only_old_running_rows_of_the_owner() {
    let w = world().await;
    let (old, young, other, queued) = (
        new_turn(&w, ME, TurnKind::TaskResult),
        new_turn(&w, ME, TurnKind::TaskResult),
        new_turn(&w, OTHER, TurnKind::TaskResult),
        new_turn(&w, ME, TurnKind::Inbound),
    );
    for t in [&old, &young, &other] {
        insert_running_row(&w, t).await;
    }
    let mut tx = w.pool.begin().await.unwrap();
    admit_inbound_turn(&mut tx, "c1", None, &queued, false)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    sqlx::query("UPDATE turn SET started_at = now() - interval '5 minutes' WHERE id = ANY($1)")
        .bind(vec![old.id, other.id])
        .execute(&w.pool)
        .await
        .unwrap();
    let got = list_running_owned_older_than(&w.pool, ME, LEASE, &[], 10)
        .await
        .unwrap();
    assert_eq!(got.iter().map(|r| r.id).collect::<Vec<_>>(), vec![old.id]);
}

#[tokio::test]
async fn list_running_owned_older_than_leaves_out_the_excluded_rows_before_the_limit() {
    let w = world().await;
    let (live, orphan) = (
        new_turn(&w, ME, TurnKind::TaskResult),
        new_turn(&w, ME, TurnKind::TaskResult),
    );
    for t in [&live, &orphan] {
        insert_running_row(&w, t).await;
    }
    sqlx::query("UPDATE turn SET started_at = now() - interval '5 minutes' WHERE id = ANY($1)")
        .bind(vec![live.id, orphan.id])
        .execute(&w.pool)
        .await
        .unwrap();
    // The live row sorts first: with a limit of one it would hide the orphan if it were dropped after the limit.
    let got = list_running_owned_older_than(&w.pool, ME, LEASE, &[live.id], 1)
        .await
        .unwrap();
    assert_eq!(
        got.iter().map(|r| r.id).collect::<Vec<_>>(),
        vec![orphan.id]
    );
}

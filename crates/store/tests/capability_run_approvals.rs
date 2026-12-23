//! The checked park of a capability-started run (docs/specs/2026-12-22-v2-capability-run-approvals.md 5.3, 5.4, 5.5, C7..C9, C17).

use chrono::{Duration as Dur, Utc};
use kubeclaw_store::agent_run::{self, NewRun, Park, ParkRefusal, RunCounts, RunStatus, StartedBy};
use kubeclaw_store::approval_notice::ParkNotice;
use kubeclaw_store::approval_request::{
    self as ar, CapabilityParkLimits, NewParkedApproval, ParkCheck,
};
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

type RefusedRow = (
    Uuid,
    String,
    Option<String>,
    bool,
    Uuid,
    bool,
    bool,
    bool,
    bool,
);

const LEASE: std::time::Duration = std::time::Duration::from_secs(60);
const DIGEST: &str = "abababababababababababababababababababababababababababababababab";
const OTHER: &str = "cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd";
const TOOL: &str = "mail__send";

struct World {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    user: Uuid,
    conv: Uuid,
}

async fn world() -> World {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "c1", "none").await;
    let user = insert_user(&pool, "alice", None, "active").await;
    let conv = new_conv(&pool, "room").await;
    World {
        pool,
        _g: g,
        user,
        conv,
    }
}

async fn new_conv(pool: &PgPool, r: &str) -> Uuid {
    sqlx::query_scalar("INSERT INTO conversation (id, channel_instance_id, conversation_ref) VALUES (gen_random_uuid(), 'c1', $1) RETURNING id")
        .bind(r)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// A running `source 'capability'` parent task of `user`.
async fn parent_of(w: &World, user: Uuid) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, conversation_ref, \
         conversation_id, origin_turn_id, description, deadline_at) \
         VALUES ($1, 'capability', 'echo', $2, $2, $3, 'c1', 'room', $4, 't1', 'parent', now() + interval '1 hour')",
    )
    .bind(id)
    .bind(format!("ext-{id}"))
    .bind(user)
    .bind(w.conv)
    .execute(&w.pool)
    .await
    .unwrap();
    id
}

async fn parent(w: &World) -> Uuid {
    parent_of(w, w.user).await
}

/// A running agent child task of `parent` (or without a parent) and a running run on it, owned by the returned owner.
async fn child_for(
    w: &World,
    user: Uuid,
    parent: Option<Uuid>,
    by: StartedBy,
) -> (Uuid, Uuid, Uuid) {
    let t = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, conversation_ref, \
         conversation_id, origin_turn_id, description, deadline_at, parent_task_id) \
         VALUES ($1, 'agent', 'general', $2, $2, $3, 'c1', 'room', $4, 't1', 'child', now() + interval '1 hour', $5)",
    )
    .bind(t)
    .bind(format!("agent:{t}"))
    .bind(user)
    .bind(w.conv)
    .bind(parent)
    .execute(&w.pool)
    .await
    .unwrap();
    let owner = Uuid::new_v4();
    let run = agent_run::insert(&w.pool, &new_run(w, user, t, by), owner, LEASE, None)
        .await
        .unwrap();
    (run, t, owner)
}

async fn child(w: &World, parent: Uuid, by: StartedBy) -> (Uuid, Uuid, Uuid) {
    child_for(w, w.user, Some(parent), by).await
}

fn new_run(w: &World, user: Uuid, task: Uuid, by: StartedBy) -> NewRun {
    NewRun {
        chain_depth: 0,
        started_by: by,
        started_via: (by == StartedBy::Capability).then(|| "capability:echo".to_string()),
        approval_reachable: true,
        run_depth: 0,
        parent_run_id: None,
        api_key: None,
        attachments: vec![],
        id: None,
        profile: "general".into(),
        mode: "background".into(),
        principal: user,
        conversation_id: w.conv,
        channel_instance_id: "c1".into(),
        conversation_ref: "room".into(),
        parent_turn_id: "turn-1".into(),
        parent_tool_use_id: "tu-1".into(),
        task_id: Some(task),
        status: RunStatus::Running,
        profile_snapshot: json!({"name": "general"}),
        effective_tools: json!(["echo"]),
        model: None,
        task_text: "look into it".into(),
    }
}

fn counts() -> RunCounts {
    RunCounts {
        iterations: 2,
        tool_calls: 2,
        model_calls: 2,
        input_tokens: 20,
        output_tokens: 10,
    }
}

fn req(user: Uuid, id: Uuid, digest: &str, reasons: Value) -> NewParkedApproval {
    NewParkedApproval {
        id,
        principal: user,
        turn_id: "bg-turn".into(),
        channel_instance: "c1".into(),
        conversation_ref: "room".into(),
        tool: TOOL.into(),
        source: json!({"kind": "agent", "profile": "general"}),
        reasons,
        rewritten_by: None,
        arguments_sha256: digest.into(),
        rationale: Some("because".into()),
        expires_at: Utc::now() + Dur::hours(2),
        required_resources: Some(vec!["tool:mail__send".into()]),
        channel_code_hash: None,
        owner_subject: None,
    }
}

fn call(id: Uuid, digest: &str) -> Value {
    json!({"approval_id": id.to_string(), "tool_use_id": "tu-9", "tool": TOOL, "canonical_args": "{}",
           "arguments_sha256": digest, "reasons": [{"kind": "approval_tools"}], "rewritten_by": null})
}

/// The store-test replica of the coordinator's key rule: an `approval_tools` only denial is the tool key, anything else is per call.
fn key_of(digest: &str, reasons: &Value) -> String {
    let only_tools = reasons
        .as_array()
        .is_some_and(|a| a.iter().all(|r| r["kind"] == "approval_tools"));
    if only_tools {
        TOOL.to_string()
    } else {
        format!("{TOOL}#{digest}")
    }
}

async fn check_with(
    w: &World,
    run: Uuid,
    user: Uuid,
    digest: &str,
    reasons: Value,
    limits: &CapabilityParkLimits,
) -> ParkCheck {
    let wanted = key_of(digest, &reasons);
    let mut conn = w.pool.acquire().await.unwrap();
    ar::capability_park_check(
        &mut conn,
        run,
        user,
        TOOL,
        &move |d, r| key_of(d, r) == wanted,
        limits,
    )
    .await
    .unwrap()
}

async fn check(w: &World, run: Uuid) -> ParkCheck {
    check_with(
        w,
        run,
        w.user,
        DIGEST,
        json!([{"kind": "approval_tools"}]),
        &CapabilityParkLimits::default(),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn seed(
    w: &World,
    run: Uuid,
    user: Uuid,
    tool: &str,
    digest: &str,
    reasons: Value,
    state: &str,
    resolution: Option<&str>,
    parked: bool,
    age_secs: i64,
    expired: bool,
) -> Uuid {
    let id = Uuid::new_v4();
    let decided = state != "pending";
    sqlx::query(
        "INSERT INTO approval_request (id, principal, turn_id, channel_instance, conversation_ref, tool, source, reasons, arguments_sha256, \
         expires_at, agent_run_id, parked, state, resolution, decided_at, created_at) \
         VALUES ($1, $2, 'bg-turn', 'c1', 'room', $3, '{\"kind\":\"agent\"}', $4, $5, \
         CASE WHEN $11 THEN now() - interval '1 minute' ELSE now() + interval '1 hour' END, $6, $7, $8, $9, \
         CASE WHEN $10 THEN now() - make_interval(secs => $12) END, now() - make_interval(secs => $12))",
    )
    .bind(id)
    .bind(user)
    .bind(tool)
    .bind(reasons)
    .bind(digest)
    .bind(run)
    .bind(parked)
    .bind(state)
    .bind(resolution)
    .bind(decided)
    .bind(expired)
    .bind(age_secs as f64)
    .execute(&w.pool)
    .await
    .unwrap();
    id
}

async fn deny(w: &World, run: Uuid, digest: &str, reasons: Value, resolution: &str) -> Uuid {
    seed(
        w,
        run,
        w.user,
        TOOL,
        digest,
        reasons,
        "denied",
        Some(resolution),
        true,
        10,
        false,
    )
    .await
}

async fn pend(w: &World, run: Uuid) -> Uuid {
    seed(
        w,
        run,
        w.user,
        TOOL,
        DIGEST,
        json!([{"kind": "approval_tools"}]),
        "pending",
        None,
        true,
        10,
        false,
    )
    .await
}

fn rows_of(n: usize) -> Vec<Value> {
    (0..n)
        .map(|i| json!([{"type": "text", "text": format!("m{i}")}]))
        .collect()
}

struct Parkit<'a> {
    notice: Option<ParkNotice>,
    digest: &'a str,
    reasons: Value,
    limits: CapabilityParkLimits,
    wanted_digest: Option<&'a str>,
}

impl Default for Parkit<'_> {
    fn default() -> Self {
        Parkit {
            notice: None,
            digest: DIGEST,
            reasons: json!([{"kind": "approval_tools"}]),
            limits: CapabilityParkLimits::default(),
            wanted_digest: None,
        }
    }
}

async fn park(
    pool: &PgPool,
    user: Uuid,
    run: Uuid,
    owner: Uuid,
    approval: Uuid,
    p: Parkit<'_>,
) -> anyhow::Result<Park> {
    let content = rows_of(2);
    let rows: Vec<(&str, &Value, Option<i32>)> =
        content.iter().map(|c| ("assistant", c, Some(3))).collect();
    let wanted = key_of(p.wanted_digest.unwrap_or(p.digest), &p.reasons);
    agent_run::park_run(
        pool,
        run,
        owner,
        0,
        1,
        &rows,
        &counts(),
        req(user, approval, p.digest, p.reasons.clone()),
        p.notice,
        call(approval, p.digest),
        10,
        &move |d, r| key_of(d, r) == wanted,
        &p.limits,
    )
    .await
}

async fn run_status(w: &World, run: Uuid) -> String {
    agent_run::get(&w.pool, run).await.unwrap().unwrap().status
}

async fn count(w: &World, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(&w.pool).await.unwrap()
}

async fn events_of(w: &World, approval: Uuid) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM approval_event WHERE approval_id = $1")
        .bind(approval)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

async fn deadlocks(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT deadlocks FROM pg_stat_database WHERE datname = current_database()")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Poll `pg_stat_activity` until a backend running a query containing `fragment` waits on a lock (20 ms steps, 10 s cap).
async fn wait_blocked(pool: &PgPool, fragment: &str) {
    for _ in 0..500 {
        let n: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() AND wait_event_type = 'Lock' AND query LIKE $1 AND pid <> pg_backend_pid()",
        )
        .bind(format!("%{fragment}%"))
        .fetch_one(pool)
        .await
        .unwrap();
        if n > 0 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("no backend blocked on a lock in a query containing {fragment:?}");
}

fn tools_reasons() -> Value {
    json!([{"kind": "approval_tools"}])
}

// ---- capability_park_check -------------------------------------------------------------------------------------------------

#[tokio::test]
async fn check_is_clear_with_no_denials_and_no_pending() {
    let w = world().await;
    let p = parent(&w).await;
    let (run, _, _) = child(&w, p, StartedBy::Capability).await;
    assert_eq!(check(&w, run).await, ParkCheck::Clear);
}

#[tokio::test]
async fn check_sibling_denial_matches_by_tool_key_and_by_call_key() {
    let lim = CapabilityParkLimits::default();
    // approval_tools: the Tool key, so a different digest of the same tool is blocked.
    let w = world().await;
    let p = parent(&w).await;
    let (run, _, _) = child(&w, p, StartedBy::Capability).await;
    let (sib, _, _) = child(&w, p, StartedBy::Capability).await;
    deny(&w, sib, DIGEST, tools_reasons(), "api").await;
    assert_eq!(
        check_with(&w, run, w.user, OTHER, tools_reasons(), &lim).await,
        ParkCheck::RepeatDeclined
    );
    // guard_ask and sandbox_approval: the call key, so only the same digest is blocked.
    for kind in ["guard_ask", "sandbox_approval"] {
        let w = world().await;
        let p = parent(&w).await;
        let (run, _, _) = child(&w, p, StartedBy::Capability).await;
        let (sib, _, _) = child(&w, p, StartedBy::Capability).await;
        let reasons = json!([{"kind": kind}]);
        deny(&w, sib, DIGEST, reasons.clone(), "api").await;
        assert_eq!(
            check_with(&w, run, w.user, OTHER, reasons.clone(), &lim).await,
            ParkCheck::Clear,
            "{kind} other digest"
        );
        assert_eq!(
            check_with(&w, run, w.user, DIGEST, reasons, &lim).await,
            ParkCheck::RepeatDeclined,
            "{kind} same digest"
        );
    }
}

#[tokio::test]
async fn check_ignores_expired_other_parent_model_started_and_operator_distinction() {
    let w = world().await;
    let p = parent(&w).await;
    let (run, _, _) = child(&w, p, StartedBy::Capability).await;
    // an expired sibling request
    let (s1, _, _) = child(&w, p, StartedBy::Capability).await;
    seed(
        &w,
        s1,
        w.user,
        TOOL,
        DIGEST,
        tools_reasons(),
        "expired",
        Some("timeout"),
        true,
        10,
        false,
    )
    .await;
    // a denial under another parent
    let p2 = parent(&w).await;
    let (s2, _, _) = child(&w, p2, StartedBy::Capability).await;
    deny(&w, s2, DIGEST, tools_reasons(), "api").await;
    // a denial by a model-started run under the same parent
    let (s3, _, _) = child(&w, p, StartedBy::Model).await;
    deny(&w, s3, DIGEST, tools_reasons(), "api").await;
    // a denial of another tool
    let (s4, _, _) = child(&w, p, StartedBy::Capability).await;
    seed(
        &w,
        s4,
        w.user,
        "mail__read",
        DIGEST,
        tools_reasons(),
        "denied",
        Some("api"),
        true,
        10,
        false,
    )
    .await;
    assert_eq!(check(&w, run).await, ParkCheck::Clear);
    // an operator denial and a delegate denial both count
    for resolution in ["admin", "delegate"] {
        let w = world().await;
        let p = parent(&w).await;
        let (run, _, _) = child(&w, p, StartedBy::Capability).await;
        let (sib, _, _) = child(&w, p, StartedBy::Capability).await;
        deny(&w, sib, DIGEST, tools_reasons(), resolution).await;
        assert_eq!(
            check(&w, run).await,
            ParkCheck::RepeatDeclined,
            "{resolution}"
        );
    }
}

#[tokio::test]
async fn check_limits_use_greater_or_equal() {
    let lim = CapabilityParkLimits::default();
    assert_eq!((lim.per_task, lim.per_user, lim.per_hour), (1, 3, 10));
    // per task: one pending parked request of a sibling under the same parent
    let w = world().await;
    let p = parent(&w).await;
    let (run, _, _) = child(&w, p, StartedBy::Capability).await;
    let (sib, _, _) = child(&w, p, StartedBy::Capability).await;
    pend(&w, sib).await;
    assert_eq!(check(&w, run).await, ParkCheck::Backlog);
    // per user: three pending under three other parents, two is clear
    let w = world().await;
    let p = parent(&w).await;
    let (run, _, _) = child(&w, p, StartedBy::Capability).await;
    for i in 0..3 {
        let po = parent(&w).await;
        let (s, _, _) = child(&w, po, StartedBy::Capability).await;
        pend(&w, s).await;
        let got = check(&w, run).await;
        assert_eq!(
            got,
            if i < 2 {
                ParkCheck::Clear
            } else {
                ParkCheck::Backlog
            },
            "after {} pending",
            i + 1
        );
    }
    // per hour: ten rows of any state but refused, in the last hour, capability-created and parked
    let w = world().await;
    let p = parent(&w).await;
    let (run, _, _) = child(&w, p, StartedBy::Capability).await;
    let (sib, _, _) = child(&w, p, StartedBy::Capability).await;
    for i in 0..10 {
        let state = ["approved", "denied", "expired", "cancelled"][i % 4];
        let res = ["api", "api", "timeout", "turn_cancelled"][i % 4];
        seed(
            &w,
            sib,
            w.user,
            TOOL,
            DIGEST,
            json!([{"kind": "guard_ask"}]),
            state,
            Some(res),
            true,
            60,
            false,
        )
        .await;
    }
    assert_eq!(
        check_with(&w, run, w.user, OTHER, json!([{"kind": "guard_ask"}]), &lim).await,
        ParkCheck::Backlog
    );
    // ten rows of which three are refused: nine count
    let w = world().await;
    let p = parent(&w).await;
    let (run, _, _) = child(&w, p, StartedBy::Capability).await;
    let (sib, _, _) = child(&w, p, StartedBy::Capability).await;
    for i in 0..10 {
        let (state, res) = if i < 3 {
            ("refused", "approval_backlog")
        } else {
            ("approved", "api")
        };
        seed(
            &w,
            sib,
            w.user,
            TOOL,
            DIGEST,
            json!([{"kind": "guard_ask"}]),
            state,
            Some(res),
            true,
            60,
            false,
        )
        .await;
    }
    assert_eq!(
        check_with(&w, run, w.user, OTHER, json!([{"kind": "guard_ask"}]), &lim).await,
        ParkCheck::Clear
    );
    // older than an hour, and model-started, rows do not count
    let w = world().await;
    let p = parent(&w).await;
    let (run, _, _) = child(&w, p, StartedBy::Capability).await;
    let (sib, _, _) = child(&w, p, StartedBy::Capability).await;
    let (msib, _, _) = child(&w, p, StartedBy::Model).await;
    for _ in 0..10 {
        seed(
            &w,
            sib,
            w.user,
            TOOL,
            DIGEST,
            json!([{"kind": "guard_ask"}]),
            "approved",
            Some("api"),
            true,
            3700,
            false,
        )
        .await;
        seed(
            &w,
            msib,
            w.user,
            TOOL,
            DIGEST,
            json!([{"kind": "guard_ask"}]),
            "approved",
            Some("api"),
            true,
            60,
            false,
        )
        .await;
    }
    assert_eq!(
        check_with(&w, run, w.user, OTHER, json!([{"kind": "guard_ask"}]), &lim).await,
        ParkCheck::Clear
    );
}

#[tokio::test]
async fn check_counts_a_pending_request_past_expiry_until_swept() {
    let w = world().await;
    let p = parent(&w).await;
    let (run, _, _) = child(&w, p, StartedBy::Capability).await;
    let (sib, _, _) = child(&w, p, StartedBy::Capability).await;
    seed(
        &w,
        sib,
        w.user,
        TOOL,
        DIGEST,
        tools_reasons(),
        "pending",
        None,
        true,
        10,
        true,
    )
    .await;
    assert_eq!(check(&w, run).await, ParkCheck::Backlog, "per task");
    let w = world().await;
    let p = parent(&w).await;
    let (run, _, _) = child(&w, p, StartedBy::Capability).await;
    for _ in 0..3 {
        let po = parent(&w).await;
        let (s, _, _) = child(&w, po, StartedBy::Capability).await;
        seed(
            &w,
            s,
            w.user,
            TOOL,
            DIGEST,
            tools_reasons(),
            "pending",
            None,
            true,
            10,
            true,
        )
        .await;
    }
    assert_eq!(check(&w, run).await, ParkCheck::Backlog, "per user");
}

#[tokio::test]
async fn check_with_no_parent_task_fails_closed() {
    let w = world().await;
    let (run, _, _) = child_for(&w, w.user, None, StartedBy::Capability).await;
    assert_eq!(check(&w, run).await, ParkCheck::Backlog);
}

#[tokio::test]
async fn sibling_denied_of_run_returns_only_denied_of_siblings_newest_200() {
    let w = world().await;
    let p = parent(&w).await;
    let (run, _, _) = child(&w, p, StartedBy::Capability).await;
    let (sib, _, _) = child(&w, p, StartedBy::Capability).await;
    let (msib, _, _) = child(&w, p, StartedBy::Model).await;
    for i in 0..201 {
        seed(
            &w,
            sib,
            w.user,
            TOOL,
            &format!("{i:064}"),
            tools_reasons(),
            "denied",
            Some("api"),
            true,
            1000 - i,
            false,
        )
        .await;
    }
    deny(&w, run, DIGEST, tools_reasons(), "api").await;
    deny(&w, msib, DIGEST, tools_reasons(), "api").await;
    seed(
        &w,
        sib,
        w.user,
        TOOL,
        DIGEST,
        tools_reasons(),
        "expired",
        Some("timeout"),
        true,
        5,
        false,
    )
    .await;
    let got = ar::sibling_denied_of_run(&w.pool, run).await.unwrap();
    assert_eq!(got.len(), 200);
    assert!(got.iter().all(|d| d.state == "denied" && d.tool == TOOL));
    // newest first: i = 200 is the newest (smallest age), i = 0 (the oldest) is the one dropped
    assert_eq!(got[0].arguments_sha256, format!("{:064}", 200));
    assert!(got
        .iter()
        .all(|d| d.arguments_sha256 != format!("{:064}", 0)));
    let own = ar::sibling_denied_of_run(&w.pool, sib).await.unwrap();
    assert!(own.iter().any(|d| d.arguments_sha256 == DIGEST), "a sibling sees the denial of the capability-started run under the same parent (the model-started run's denial does not count)");
}

// ---- park_run --------------------------------------------------------------------------------------------------------------

fn notice() -> ParkNotice {
    ParkNotice {
        text: "approve it".into(),
        code_hash: "f".repeat(64),
        channel_approve: true,
    }
}

#[tokio::test]
async fn park_run_clear_path_for_a_capability_run() {
    let w = world().await;
    let p = parent(&w).await;
    let (run, _, owner) = child(&w, p, StartedBy::Capability).await;
    let a = Uuid::new_v4();
    let got = park(
        &w.pool,
        w.user,
        run,
        owner,
        a,
        Parkit {
            notice: Some(notice()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(got, Park::Parked);
    assert_eq!(run_status(&w, run).await, "waiting");
    let st: (String, bool, Option<String>) = sqlx::query_as(
        "SELECT state, parked, channel_code_hash FROM approval_request WHERE id = $1",
    )
    .bind(a)
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!((st.0.as_str(), st.1), ("pending", true));
    assert!(st.2.is_some());
    assert_eq!(count(&w, "SELECT count(*) FROM approval_notice").await, 1);
}

async fn refused_row_asserts(w: &World, run: Uuid, a: Uuid, resolution: &str) {
    let r = agent_run::get(&w.pool, run).await.unwrap().unwrap();
    assert_eq!(r.status, "pending");
    assert!(r.owner_instance.is_none() && r.lease_until.is_none());
    assert_eq!(r.approvals, 1);
    assert!(agent_run::parked_call_of(&w.pool, run)
        .await
        .unwrap()
        .is_some());
    let seqs: Vec<i32> =
        sqlx::query_scalar("SELECT seq FROM agent_run_message WHERE run_id = $1 ORDER BY seq")
            .bind(run)
            .fetch_all(&w.pool)
            .await
            .unwrap();
    assert_eq!(seqs, vec![1, 2]);
    let rows: Vec<RefusedRow> = sqlx::query_as(
        "SELECT id, state, resolution, parked, agent_run_id, decided_at IS NOT NULL, channel_code_hash IS NULL, owner_subject IS NULL, \
         expires_at = (SELECT t.deadline_at FROM task t WHERE t.id = (SELECT task_id FROM agent_run WHERE id = $1)) \
         FROM approval_request WHERE agent_run_id = $1 AND state = 'refused'",
    )
    .bind(run)
    .fetch_all(&w.pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(
        (row.0, row.1.as_str(), row.2.as_deref(), row.3, row.4),
        (a, "refused", Some(resolution), true, run)
    );
    assert!(row.5, "decided_at is set");
    assert!(row.6, "channel_code_hash is NULL");
    assert!(row.7, "owner_subject is NULL");
    assert!(row.8, "expiry is clamped to the task deadline");
    assert_eq!(
        count(w, "SELECT count(*) FROM approval_notice").await,
        0,
        "no notice"
    );
    let aud: Vec<(String, String, String, Option<Uuid>)> =
        sqlx::query_as("SELECT reason, via, verdict, agent_run_id FROM authz_audit WHERE resource LIKE 'approval:%'").fetch_all(&w.pool).await.unwrap();
    assert_eq!(
        aud,
        vec![(
            resolution.to_string(),
            "channel:c1".to_string(),
            "deny".to_string(),
            Some(run)
        )]
    );
    assert_eq!(events_of(w, a).await, 0, "no approval_event");
}

#[tokio::test]
async fn park_run_refuses_on_a_sibling_denial_and_on_each_limit() {
    // sibling denial
    let w = world().await;
    let p = parent(&w).await;
    let (run, _, owner) = child(&w, p, StartedBy::Capability).await;
    let (sib, _, _) = child(&w, p, StartedBy::Capability).await;
    deny(&w, sib, DIGEST, tools_reasons(), "api").await;
    let a = Uuid::new_v4();
    let got = park(
        &w.pool,
        w.user,
        run,
        owner,
        a,
        Parkit {
            notice: Some(notice()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(got, Park::Refused(ParkRefusal::RepeatDeclined));
    refused_row_asserts(&w, run, a, "repeat_declined").await;
    // each limit
    for (cause, limits) in [
        (
            "task",
            CapabilityParkLimits {
                per_task: 1,
                per_user: 99,
                per_hour: 99,
            },
        ),
        (
            "user",
            CapabilityParkLimits {
                per_task: 99,
                per_user: 1,
                per_hour: 99,
            },
        ),
        (
            "hour",
            CapabilityParkLimits {
                per_task: 99,
                per_user: 99,
                per_hour: 1,
            },
        ),
    ] {
        let w = world().await;
        let p = parent(&w).await;
        let (run, _, owner) = child(&w, p, StartedBy::Capability).await;
        let (sib, _, _) = child(&w, p, StartedBy::Capability).await;
        pend(&w, sib).await;
        let a = Uuid::new_v4();
        let got = park(
            &w.pool,
            w.user,
            run,
            owner,
            a,
            Parkit {
                notice: Some(notice()),
                limits,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(got, Park::Refused(ParkRefusal::ApprovalBacklog), "{cause}");
        refused_row_asserts(&w, run, a, "approval_backlog").await;
        assert_eq!(ParkRefusal::ApprovalBacklog.as_str(), "approval_backlog");
        assert_eq!(ParkRefusal::RepeatDeclined.as_str(), "repeat_declined");
    }
}

#[tokio::test]
async fn park_run_does_not_check_a_model_started_run() {
    let w = world().await;
    let p = parent(&w).await;
    let (run, _, owner) = child(&w, p, StartedBy::Model).await;
    let (sib, _, _) = child(&w, p, StartedBy::Capability).await;
    deny(&w, sib, DIGEST, tools_reasons(), "api").await;
    pend(&w, sib).await;
    let got = park(
        &w.pool,
        w.user,
        run,
        owner,
        Uuid::new_v4(),
        Parkit::default(),
    )
    .await
    .unwrap();
    assert_eq!(got, Park::Parked);
    assert_eq!(run_status(&w, run).await, "waiting");
}

#[tokio::test]
async fn park_run_fenced_task_ended_cap_reached_write_nothing_for_a_capability_run() {
    let w = world().await;
    let p = parent(&w).await;
    let (sib, _, _) = child(&w, p, StartedBy::Capability).await;
    pend(&w, sib).await; // a refusal would be the result of a check that passes the fence
                         // fenced: a foreign owner
    let (run, _, _) = child(&w, p, StartedBy::Capability).await;
    let got = park(
        &w.pool,
        w.user,
        run,
        Uuid::new_v4(),
        Uuid::new_v4(),
        Parkit::default(),
    )
    .await
    .unwrap();
    assert_eq!(got, Park::Fenced);
    assert_eq!(run_status(&w, run).await, "running");
    // cap reached
    let (run2, _, owner2) = child(&w, p, StartedBy::Capability).await;
    sqlx::query("UPDATE agent_run SET approvals = 10 WHERE id = $1")
        .bind(run2)
        .execute(&w.pool)
        .await
        .unwrap();
    let got = park(
        &w.pool,
        w.user,
        run2,
        owner2,
        Uuid::new_v4(),
        Parkit::default(),
    )
    .await
    .unwrap();
    assert_eq!(got, Park::CapReached);
    // task ended
    let (run3, t3, owner3) = child(&w, p, StartedBy::Capability).await;
    sqlx::query("UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'test' WHERE id = $1").bind(t3).execute(&w.pool).await.unwrap();
    let got = park(
        &w.pool,
        w.user,
        run3,
        owner3,
        Uuid::new_v4(),
        Parkit::default(),
    )
    .await
    .unwrap();
    assert_eq!(got, Park::TaskEnded);
    assert_eq!(
        count(
            &w,
            "SELECT count(*) FROM approval_request WHERE state = 'refused'"
        )
        .await,
        0
    );
    assert_eq!(
        count(
            &w,
            "SELECT count(*) FROM authz_audit WHERE resource LIKE 'approval:%'"
        )
        .await,
        0
    );
    assert_eq!(count(&w, "SELECT count(*) FROM agent_run_message").await, 0);
}

#[tokio::test]
async fn park_run_collision_is_decided_before_the_checks() {
    let w = world().await;
    let p = parent(&w).await;
    let (run, _, owner) = child(&w, p, StartedBy::Capability).await;
    let (sib, _, _) = child(&w, p, StartedBy::Capability).await;
    // a pending parked request of the same conversation with the code hash the notice carries; it also trips the per-task limit
    let first = pend(&w, sib).await;
    sqlx::query("UPDATE approval_request SET channel_code_hash = $2 WHERE id = $1")
        .bind(first)
        .bind("f".repeat(64))
        .execute(&w.pool)
        .await
        .unwrap();
    let got = park(
        &w.pool,
        w.user,
        run,
        owner,
        Uuid::new_v4(),
        Parkit {
            notice: Some(notice()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(got, Park::CodeCollision);
    assert_eq!(run_status(&w, run).await, "running");
    assert_eq!(
        count(
            &w,
            "SELECT count(*) FROM approval_request WHERE state = 'refused'"
        )
        .await,
        0
    );
    assert_eq!(
        count(
            &w,
            "SELECT count(*) FROM authz_audit WHERE resource LIKE 'approval:%'"
        )
        .await,
        0
    );
    assert_eq!(count(&w, "SELECT count(*) FROM agent_run_message").await, 0);
}

// ---- concurrency -----------------------------------------------------------------------------------------------------------

#[tokio::test]
async fn two_sibling_parks_under_per_task_one_have_one_waiting_one_refused() {
    for _ in 0..3 {
        let w = world().await;
        let p = parent(&w).await;
        let (r1, _, o1) = child(&w, p, StartedBy::Capability).await;
        let (r2, _, o2) = child(&w, p, StartedBy::Capability).await;
        let (a1, a2) = (Uuid::new_v4(), Uuid::new_v4());
        let lim = CapabilityParkLimits {
            per_task: 1,
            per_user: 99,
            per_hour: 99,
        };
        let (g1, g2) = tokio::join!(
            park(
                &w.pool,
                w.user,
                r1,
                o1,
                a1,
                Parkit {
                    limits: lim,
                    digest: DIGEST,
                    reasons: json!([{"kind": "guard_ask"}]),
                    wanted_digest: Some(DIGEST),
                    ..Default::default()
                }
            ),
            park(
                &w.pool,
                w.user,
                r2,
                o2,
                a2,
                Parkit {
                    limits: lim,
                    digest: OTHER,
                    reasons: json!([{"kind": "guard_ask"}]),
                    wanted_digest: Some(OTHER),
                    ..Default::default()
                }
            ),
        );
        let got = [g1.unwrap(), g2.unwrap()];
        assert_eq!(
            got.iter().filter(|g| **g == Park::Parked).count(),
            1,
            "{got:?}"
        );
        assert_eq!(
            got.iter()
                .filter(|g| **g == Park::Refused(ParkRefusal::ApprovalBacklog))
                .count(),
            1,
            "{got:?}"
        );
        let mut st = [run_status(&w, r1).await, run_status(&w, r2).await];
        st.sort();
        assert_eq!(st, ["pending".to_string(), "waiting".to_string()]);
        assert_eq!(
            count(
                &w,
                "SELECT count(*) FROM approval_request WHERE state = 'pending'"
            )
            .await,
            1
        );
        assert_eq!(
            count(
                &w,
                "SELECT count(*) FROM approval_request WHERE state = 'refused'"
            )
            .await,
            1
        );
    }
}

#[tokio::test]
async fn a_blocked_park_checks_after_the_holder_commits() {
    // Interleaved on two connections: A holds the principal's park lock; the park of run 1 blocks on it; A writes the sibling's
    // pending request and commits; the park then sees it and is refused, not parked.
    let w = world().await;
    let p = parent(&w).await;
    let (r1, _, o1) = child(&w, p, StartedBy::Capability).await;
    let (r2, _, _) = child(&w, p, StartedBy::Capability).await;
    let mut a = w.pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('approval_park:' || $1::text, 0))")
        .bind(w.user)
        .execute(&mut *a)
        .await
        .unwrap();
    let (pool, user, a1) = (w.pool.clone(), w.user, Uuid::new_v4());
    let h = tokio::spawn(async move { park(&pool, user, r1, o1, a1, Parkit::default()).await });
    wait_blocked(&w.pool, "approval_park").await;
    sqlx::query(
        "INSERT INTO approval_request (id, principal, turn_id, channel_instance, conversation_ref, tool, source, reasons, arguments_sha256, \
         expires_at, agent_run_id, parked) VALUES (gen_random_uuid(), $1, 'bg-turn', 'c1', 'room', $2, '{}', '[]', $3, now() + interval '1 hour', $4, true)",
    )
    .bind(w.user)
    .bind(TOOL)
    .bind(DIGEST)
    .bind(r2)
    .execute(&mut *a)
    .await
    .unwrap();
    a.commit().await.unwrap();
    assert_eq!(
        h.await.unwrap().unwrap(),
        Park::Refused(ParkRefusal::ApprovalBacklog)
    );
    assert_eq!(run_status(&w, r1).await, "pending");
}

#[tokio::test]
async fn five_parks_of_one_user_under_per_user_three() {
    let w = world().await;
    let lim = CapabilityParkLimits {
        per_task: 99,
        per_user: 3,
        per_hour: 99,
    };
    let mut set = Vec::new();
    for _ in 0..5 {
        let p = parent(&w).await;
        let (run, _, owner) = child(&w, p, StartedBy::Capability).await;
        set.push((run, owner));
    }
    let mut hs = Vec::new();
    for (run, owner) in set.clone() {
        let (pool, user) = (w.pool.clone(), w.user);
        hs.push(tokio::spawn(async move {
            park(
                &pool,
                user,
                run,
                owner,
                Uuid::new_v4(),
                Parkit {
                    limits: lim,
                    ..Default::default()
                },
            )
            .await
        }));
    }
    let mut got = Vec::new();
    for h in hs {
        got.push(h.await.unwrap().unwrap());
    }
    assert_eq!(
        got.iter().filter(|g| **g == Park::Parked).count(),
        3,
        "{got:?}"
    );
    assert_eq!(
        got.iter()
            .filter(|g| **g == Park::Refused(ParkRefusal::ApprovalBacklog))
            .count(),
        2,
        "{got:?}"
    );
    assert_eq!(
        count(
            &w,
            "SELECT count(*) FROM agent_run WHERE status = 'waiting'"
        )
        .await,
        3
    );
    assert_eq!(
        count(
            &w,
            "SELECT count(*) FROM agent_run WHERE status = 'pending'"
        )
        .await,
        2
    );
}

#[tokio::test]
async fn park_lock_order_has_no_deadlock_against_a_parent_end() {
    // Interleaved on three connections, forcing the parent end to land in the middle of the park: A holds the principal's park lock; the
    // park of the child locks its task row and blocks on A; the parent's end then updates the parent row and its trigger waits on the
    // child row the park holds; A commits. The park (which never needs the parent row) finishes first and the end follows: no deadlock.
    let w = world().await;
    let p = parent(&w).await;
    let (run, _, owner) = child(&w, p, StartedBy::Capability).await;
    let dl = deadlocks(&w.pool).await;
    let mut a = w.pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('approval_park:' || $1::text, 0))")
        .bind(w.user)
        .execute(&mut *a)
        .await
        .unwrap();
    let (pool, user) = (w.pool.clone(), w.user);
    let parked = tokio::spawn(async move {
        park(
            &pool,
            user,
            run,
            owner,
            Uuid::new_v4(),
            Parkit {
                notice: Some(ParkNotice {
                    text: "t".into(),
                    code_hash: Uuid::new_v4().simple().to_string()
                        + &Uuid::new_v4().simple().to_string(),
                    channel_approve: true,
                }),
                ..Default::default()
            },
        )
        .await
    });
    wait_blocked(&w.pool, "approval_park").await;
    let pool = w.pool.clone();
    let ended = tokio::spawn(async move {
        sqlx::query("UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'parent-end-test' WHERE id = $1")
            .bind(p)
            .execute(&pool)
            .await
            .unwrap();
    });
    // The end holds the parent row and waits (in its trigger) for the child row the park holds.
    wait_blocked(&w.pool, "parent-end-test").await;
    assert!(!ended.is_finished(), "the end waits for the park");
    a.commit().await.unwrap();
    assert_eq!(parked.await.unwrap().unwrap(), Park::Parked);
    ended.await.unwrap();
    assert_eq!(deadlocks(&w.pool).await, dl, "no deadlock");
    let child_task: String = sqlx::query_scalar(
        "SELECT t.status FROM task t JOIN agent_run a ON a.task_id = t.id WHERE a.id = $1",
    )
    .bind(run)
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(
        child_task, "cancelled",
        "the parent's end then cancelled the child"
    );
}

#[tokio::test]
async fn a_refused_row_survives_the_parent_ending_before_the_reclaim() {
    let w = world().await;
    let p = parent(&w).await;
    let (run, _, owner) = child(&w, p, StartedBy::Capability).await;
    let (sib, _, _) = child(&w, p, StartedBy::Capability).await;
    deny(&w, sib, DIGEST, tools_reasons(), "api").await;
    let a = Uuid::new_v4();
    assert_eq!(
        park(&w.pool, w.user, run, owner, a, Parkit::default())
            .await
            .unwrap(),
        Park::Refused(ParkRefusal::RepeatDeclined)
    );
    let audits = count(
        &w,
        "SELECT count(*) FROM authz_audit WHERE resource LIKE 'approval:%'",
    )
    .await;
    sqlx::query("UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'test' WHERE id = $1").bind(p).execute(&w.pool).await.unwrap();
    let (ended, cancelled) = agent_run::finish_pending_of_ended_tasks_detailed(&w.pool)
        .await
        .unwrap();
    assert!(ended.iter().any(|r| r.id == run), "the run ends");
    assert!(cancelled.is_empty(), "no request is cancelled");
    assert_eq!(run_status(&w, run).await, "cancelled");
    let st: (String, Option<String>) =
        sqlx::query_as("SELECT state, resolution FROM approval_request WHERE id = $1")
            .bind(a)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(
        st,
        ("refused".to_string(), Some("repeat_declined".to_string()))
    );
    assert_eq!(events_of(&w, a).await, 0);
    assert_eq!(
        count(
            &w,
            "SELECT count(*) FROM authz_audit WHERE resource LIKE 'approval:%'"
        )
        .await,
        audits
    );
}

fn assert_labels(r: &ar::ApprovalRow, parent: Uuid, parent_external: &str, via: &str) {
    assert_eq!(r.started_via.as_deref(), Some(via));
    assert_eq!(r.parent_task_id, Some(parent));
    assert_eq!(r.parent_task_external_id.as_deref(), Some(parent_external));
}

#[tokio::test]
async fn every_select_shape_carries_started_via_and_parent() {
    let w = world().await;
    let p = parent(&w).await;
    let ext: String = sqlx::query_scalar("SELECT external_id FROM task WHERE id = $1")
        .bind(p)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    let (run, _, _) = child(&w, p, StartedBy::Capability).await;
    let a = pend(&w, run).await;
    let via = "capability:echo";

    assert_labels(&ar::get(&w.pool, a).await.unwrap().unwrap(), p, &ext, via);
    let page = ar::list_page(&w.pool, None, None, None, 10, true)
        .await
        .unwrap();
    assert_labels(page.iter().find(|r| r.id == a).unwrap(), p, &ext, via);
    let page = ar::list_page_for(&w.pool, &[w.user], None, None, 10, true)
        .await
        .unwrap();
    assert_labels(page.iter().find(|r| r.id == a).unwrap(), p, &ext, via);
    for list in [
        ar::list_parked_pending(&w.pool, w.user).await.unwrap(),
        ar::list_parked_pending_for(&w.pool, &[w.user])
            .await
            .unwrap(),
        ar::list_parked_pending_any(&w.pool, None).await.unwrap(),
    ] {
        assert_labels(
            &list.iter().find(|r| r.row.id == a).unwrap().row,
            p,
            &ext,
            via,
        );
    }
    let page = ar::pending_page(&w.pool, None, None, 10).await.unwrap();
    assert_labels(page.iter().find(|r| r.id == a).unwrap(), p, &ext, via);
    let page = ar::pending_page_in(&w.pool, Some(&[w.user]), None, 10)
        .await
        .unwrap();
    assert_labels(page.iter().find(|r| r.id == a).unwrap(), p, &ext, via);
    let many = ar::get_many(&w.pool, &[a]).await.unwrap();
    assert_labels(&many[0], p, &ext, via);
}

#[tokio::test]
async fn a_model_started_request_has_none_of_them() {
    let w = world().await;
    let (run, _, _) = child_for(&w, w.user, None, StartedBy::Model).await;
    let a = pend(&w, run).await;
    let none = |r: &ar::ApprovalRow| {
        assert_eq!(r.started_via, None);
        assert_eq!(r.parent_task_id, None);
        assert_eq!(r.parent_task_external_id, None);
    };
    none(&ar::get(&w.pool, a).await.unwrap().unwrap());
    let parked = ar::list_parked_pending(&w.pool, w.user).await.unwrap();
    none(&parked.iter().find(|r| r.row.id == a).unwrap().row);
    none(&ar::get_many(&w.pool, &[a]).await.unwrap()[0]);
}

#[tokio::test]
async fn a_request_whose_run_was_erased_has_none() {
    let w = world().await;
    let p = parent(&w).await;
    let (run, _, _) = child(&w, p, StartedBy::Capability).await;
    let a = pend(&w, run).await;
    sqlx::query("DELETE FROM agent_run WHERE id = $1")
        .bind(run)
        .execute(&w.pool)
        .await
        .unwrap();
    let r = ar::get(&w.pool, a).await.unwrap().unwrap();
    assert_eq!(r.agent_run_id, None);
    assert_eq!(r.started_via, None);
    assert_eq!(r.parent_task_id, None);
    assert_eq!(r.parent_task_external_id, None);
}

async fn pending_id_of(w: &World, parent: Uuid, run: Uuid) -> Option<Uuid> {
    agent_run::child_run_owned(&w.pool, run, parent, w.user)
        .await
        .unwrap()
        .unwrap()
        .pending_approval_id
}

#[tokio::test]
async fn child_run_pending_approval_id_only_when_waiting_and_never_the_call() {
    let w = world().await;
    let p = parent(&w).await;
    let (run, _, owner) = child(&w, p, StartedBy::Capability).await;
    assert_eq!(
        pending_id_of(&w, p, run).await,
        None,
        "running, nothing parked"
    );
    let a = Uuid::new_v4();
    let got = park(&w.pool, w.user, run, owner, a, Parkit::default())
        .await
        .unwrap();
    assert_eq!(got, Park::Parked);
    assert_eq!(pending_id_of(&w, p, run).await, Some(a));
    let listed = agent_run::list_child_runs(&w.pool, p, w.user, None, None, 10)
        .await
        .unwrap();
    assert_eq!(listed[0].pending_approval_id, Some(a));
    // A stale parked_call on a run that left `waiting` shows nothing.
    sqlx::query("UPDATE agent_run SET status = 'running' WHERE id = $1")
        .bind(run)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(pending_id_of(&w, p, run).await, None);
    // A malformed id is None, not an error.
    sqlx::query("UPDATE agent_run SET status = 'waiting', parked_call = jsonb_set(parked_call, '{approval_id}', '\"not-a-uuid\"') WHERE id = $1")
        .bind(run)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(pending_id_of(&w, p, run).await, None);
}

#[tokio::test]
async fn a_self_refused_park_shows_no_pending_approval_id() {
    let w = world().await;
    let p = parent(&w).await;
    let (run, _, owner) = child(&w, p, StartedBy::Capability).await;
    let (sib, _, _) = child(&w, p, StartedBy::Capability).await;
    pend(&w, sib).await;
    let a = Uuid::new_v4();
    let limits = CapabilityParkLimits {
        per_task: 1,
        per_user: 99,
        per_hour: 99,
    };
    let got = park(
        &w.pool,
        w.user,
        run,
        owner,
        a,
        Parkit {
            limits,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(got, Park::Refused(ParkRefusal::ApprovalBacklog));
    // The run is `pending` with the refused id stored, and the view hides it.
    assert_eq!(run_status(&w, run).await, "pending");
    let stored = agent_run::parked_call_of(&w.pool, run)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored["approval_id"], json!(a.to_string()));
    assert_eq!(pending_id_of(&w, p, run).await, None);
}

use chrono::{DateTime, Utc};
use kubeclaw_store::conversation::{load_or_create_conversation, ConversationId};
use kubeclaw_store::task::{self, CreateOutcome, NewTask, OwnListStatus, TaskStatus};
use kubeclaw_store::PrincipalId;
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use sqlx::PgPool;

struct World {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    principal: PrincipalId,
    conv: ConversationId,
}

async fn world() -> World {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let principal = PrincipalId(insert_user(&pool, "alice", None, "active").await);
    insert_channel(&pool, "chan-1", "none").await;
    let conv = load_or_create_conversation(&pool, "chan-1", "c1")
        .await
        .unwrap();
    World {
        pool,
        _g: g,
        principal,
        conv,
    }
}

fn nt<'a>(w: &'a World, source: &'a str, capability: &'a str, external_id: &'a str) -> NewTask<'a> {
    let job = source != "capability";
    NewTask {
        scope_from: None,
        budget: None,
        max_running_per_principal: task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
        chain_depth: 0,
        source,
        id: job.then(uuid::Uuid::new_v4),
        global_cap: job.then_some(1000),
        capability,
        external_id,
        principal: w.principal,
        channel_instance: "chan-1",
        conversation_ref: "c1",
        conversation_id: w.conv.0,
        origin_turn_id: "turn-1",
        description: "scan",
        deadline_seconds: 3600,
        refuse: None,
        origin_tool: None,
        parent: None,
    }
}

async fn created(w: &World, source: &str, capability: &str, external_id: &str) -> task::TaskRow {
    let id = uuid::Uuid::new_v4();
    let key = format!("{source}:{id}");
    let mut new = nt(
        w,
        source,
        capability,
        if source == "capability" {
            external_id
        } else {
            &key
        },
    );
    if source != "capability" {
        new.id = Some(id);
    }
    match task::create_task(&w.pool, &new).await.unwrap() {
        CreateOutcome::Created(row) => row,
        other => panic!("expected Created, got {other:?}"),
    }
}

/// A local copy of the coordinator's erased rule, a fast guard only: the coordinator test `the_list_predicate_agrees_with_is_erased`
/// is what binds the predicate to the real rule.
fn erased_markers(cancelled_by: Option<&str>, conversation_ref: &str) -> bool {
    cancelled_by.is_some_and(|c| c == "system:principal_erased" || c.starts_with("self:"))
        || conversation_ref == "erased:principal"
}

async fn all_admin(w: &World) -> Vec<task::TaskRow> {
    task::list_tasks_admin(&w.pool, None, None, 500, None, None, None, None)
        .await
        .unwrap()
}

#[tokio::test]
async fn the_predicate_agrees_with_erased_markers_for_every_combination() {
    let w = world().await;
    let by = [
        None,
        Some("user:x"),
        Some("system:principal_erased"),
        Some("self:abc"),
        Some("self:"),
        Some("selfish"),
        Some("system:other"),
    ];
    let refs = ["c1", "erased:principal", "erased:principalx"];
    let mut expected = Vec::new();
    let mut n = 0;
    for b in by {
        for r in refs {
            n += 1;
            let ext = format!("t{n}");
            let row = created(&w, "capability", "a", &ext).await;
            sqlx::query(
                "UPDATE task SET cancelled_by = $2, conversation_ref = $3, \
                 status = CASE WHEN $2::text IS NULL THEN status ELSE 'cancelled' END, \
                 ended_at = CASE WHEN $2::text IS NULL THEN NULL ELSE now() END WHERE id = $1",
            )
            .bind(row.id.0)
            .bind(b)
            .bind(r)
            .execute(&w.pool)
            .await
            .unwrap();
            if !erased_markers(b, r) {
                expected.push(ext);
            }
        }
    }
    assert!(expected.len() < n && !expected.is_empty());
    let mut got: Vec<String> = task::own_list(&w.pool, "a", None, None, 500)
        .await
        .unwrap()
        .into_iter()
        .map(|v| v.external_id)
        .collect();
    got.sort();
    expected.sort();
    assert_eq!(got, expected);
    // control: the admin list keeps every row, scrubbed or not
    assert_eq!(all_admin(&w).await.len(), n);
}

#[tokio::test]
async fn own_list_returns_only_the_callers_capability_source_rows() {
    let w = world().await;
    created(&w, "capability", "a", "same").await;
    created(&w, "capability", "a", "other").await;
    created(&w, "capability", "b", "same").await;
    created(&w, "job", "a", "job-1").await;
    created(&w, "agent", "a", "agent:1").await;
    let mut got: Vec<String> = task::own_list(&w.pool, "a", None, None, 500)
        .await
        .unwrap()
        .into_iter()
        .map(|v| v.external_id)
        .collect();
    got.sort();
    assert_eq!(got, ["other", "same"]);
    let b = task::own_list(&w.pool, "b", None, None, 500).await.unwrap();
    assert_eq!(b.len(), 1);
    assert!(task::own_list(&w.pool, "nobody", None, None, 500)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn own_list_orders_newest_first_and_pages_by_keyset() {
    let w = world().await;
    let mut ids = Vec::new();
    for i in 0..5 {
        ids.push(created(&w, "capability", "a", &format!("t{i}")).await.id.0);
    }
    // ties on created_at: rows 0..3 share one instant, 3 and 4 are older/newer
    let tie: DateTime<Utc> = Utc::now() - chrono::Duration::minutes(10);
    sqlx::query("UPDATE task SET created_at = $2 WHERE id = ANY($1)")
        .bind(&ids[0..4])
        .bind(tie)
        .execute(&w.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE task SET created_at = $2 WHERE id = $1")
        .bind(ids[4])
        .bind(tie - chrono::Duration::minutes(1))
        .execute(&w.pool)
        .await
        .unwrap();
    let mut tied: Vec<_> = ids[0..4].to_vec();
    tied.sort();
    tied.reverse();
    let mut want = tied.clone();
    want.push(ids[4]);

    let all = task::own_list(&w.pool, "a", None, None, 6).await.unwrap();
    assert_eq!(all.iter().map(|v| v.id.0).collect::<Vec<_>>(), want);

    // limit + 1 rows come back
    let first = task::own_list(&w.pool, "a", None, None, 3).await.unwrap();
    assert_eq!(first.len(), 3);
    assert_eq!(first.iter().map(|v| v.id.0).collect::<Vec<_>>(), want[..3]);
    // the after position is exclusive
    let last = &first[2];
    let rest = task::own_list(&w.pool, "a", None, Some((last.created_at, last.id.0)), 10)
        .await
        .unwrap();
    assert_eq!(rest.iter().map(|v| v.id.0).collect::<Vec<_>>(), want[3..]);
}

#[tokio::test]
async fn own_list_status_filters_use_the_effective_status() {
    let w = world().await;
    let mut rows = std::collections::HashMap::new();
    for name in ["live", "overdue", "done", "bad", "cancel", "timed"] {
        rows.insert(name, created(&w, "capability", "a", name).await.id.0);
    }
    let set = |name: &str, status: &str, past: bool| {
        let pool = w.pool.clone();
        let id = rows[name];
        let status = status.to_string();
        async move {
            sqlx::query(
                "UPDATE task SET status = $2, deadline_at = CASE WHEN $3 THEN now() - interval '1 minute' ELSE deadline_at END, \
                 ended_at = CASE WHEN $2 = 'running' THEN NULL ELSE now() END, \
                 delivery_status = CASE WHEN $2 IN ('running', 'cancelled') THEN 'none' ELSE 'pending' END, \
                 cancelled_by = CASE WHEN $2 = 'cancelled' THEN 'user:x' END, \
                 result_preview = CASE WHEN $2 IN ('completed', 'failed') THEN 'r' END, \
                 result_is_error = CASE WHEN $2 IN ('completed', 'failed') THEN ($2 = 'failed') END WHERE id = $1",
            )
            .bind(id)
            .bind(status)
            .bind(past)
            .execute(&pool)
            .await
            .unwrap();
        }
    };
    set("overdue", "running", true).await;
    set("done", "completed", false).await;
    set("bad", "failed", false).await;
    set("cancel", "cancelled", false).await;
    set("timed", "timed_out", true).await;

    let all = [
        OwnListStatus::Running,
        OwnListStatus::Completed,
        OwnListStatus::Failed,
        OwnListStatus::Cancelled,
        OwnListStatus::TimedOut,
    ];
    let mut filtered: std::collections::HashMap<String, Vec<&str>> =
        std::collections::HashMap::new();
    for f in all {
        for v in task::own_list(&w.pool, "a", Some(f), None, 500)
            .await
            .unwrap()
        {
            filtered.entry(v.external_id).or_default().push(f.as_str());
        }
    }
    let viewed = |name: &'static str| {
        let pool = w.pool.clone();
        async move { task::own_view(&pool, "a", name).await.unwrap().unwrap() }
    };
    for name in ["live", "overdue", "done", "bad", "cancel", "timed"] {
        let v = viewed(name).await;
        let effective = if v.status == TaskStatus::Running && v.overdue {
            "timed_out"
        } else {
            v.status.as_str()
        };
        assert_eq!(
            filtered.get(name).map(Vec::as_slice),
            Some(&[effective][..]),
            "{name}"
        );
    }
    assert_eq!(filtered["overdue"], ["timed_out"]);
    assert_eq!(filtered["live"], ["running"]);
    assert_eq!(filtered["timed"], ["timed_out"]);
}

#[tokio::test]
async fn admin_list_filters_by_source_and_capability() {
    let w = world().await;
    let a = created(&w, "capability", "echo", "e1").await;
    let b = created(&w, "capability", "other", "o1").await;
    let j = created(&w, "job", "some-tool", "j1").await;
    let g = created(&w, "agent", "echo", "g1").await;
    let ids = |rows: Vec<task::TaskRow>| {
        let mut v: Vec<_> = rows.into_iter().map(|r| r.id).collect();
        v.sort_by_key(|i| i.0);
        v
    };
    let sorted = |mut v: Vec<task::TaskId>| {
        v.sort_by_key(|i| i.0);
        v
    };
    let list = |source: Option<&'static str>, capability: Option<&'static str>| {
        let pool = w.pool.clone();
        async move {
            task::list_tasks_admin(&pool, None, None, 100, None, None, source, capability)
                .await
                .unwrap()
        }
    };
    assert_eq!(
        ids(list(None, None).await),
        sorted(vec![a.id, b.id, j.id, g.id])
    );
    assert_eq!(
        ids(list(Some("capability"), None).await),
        sorted(vec![a.id, b.id])
    );
    assert_eq!(ids(list(Some("job"), None).await), vec![j.id]);
    assert_eq!(
        ids(list(None, Some("echo")).await),
        sorted(vec![a.id, g.id])
    );
    assert_eq!(
        ids(list(Some("capability"), Some("echo")).await),
        vec![a.id]
    );
    assert!(list(Some("job"), Some("echo")).await.is_empty());
}

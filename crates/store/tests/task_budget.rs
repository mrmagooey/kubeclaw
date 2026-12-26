use kubeclaw_store::conversation::{load_or_create_conversation, ConversationId};
use kubeclaw_store::task::{self, CreateOutcome, NewTask, MAX_RUNNING_TASKS_PER_PRINCIPAL};
use kubeclaw_store::task_budget::{self, TaskBudgetValues, MAX_BUDGET_VALUE};
use kubeclaw_store::PrincipalId;
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use sqlx::PgPool;
use uuid::Uuid;

struct World {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    principal: PrincipalId,
    channel: String,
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
        channel: "chan-1".into(),
        conv,
    }
}

fn nt<'a>(w: &'a World, external_id: &'a str, budget: Option<TaskBudgetValues>) -> NewTask<'a> {
    NewTask {
        scope_from: None,
        chain_depth: 0,
        source: "capability",
        id: None,
        global_cap: None,
        capability: "echo",
        external_id,
        principal: w.principal,
        channel_instance: &w.channel,
        conversation_ref: "c1",
        conversation_id: w.conv.0,
        origin_turn_id: "turn-1",
        description: "scan example.org",
        deadline_seconds: 3600,
        refuse: None,
        origin_tool: None,
        parent: None,
        budget,
        max_running_per_principal: MAX_RUNNING_TASKS_PER_PRINCIPAL,
    }
}

async fn created(w: &World, external_id: &str, budget: Option<TaskBudgetValues>) -> task::TaskRow {
    match task::create_task(&w.pool, &nt(w, external_id, budget))
        .await
        .unwrap()
    {
        CreateOutcome::Created(row) => row,
        other => panic!("expected Created, got {other:?}"),
    }
}

fn both(t: i64, c: i64) -> Option<TaskBudgetValues> {
    Some(TaskBudgetValues {
        tokens: Some(t),
        cost_microusd: Some(c),
    })
}

async fn raw_insert(
    pool: &PgPool,
    w: &World,
    source: &str,
    tokens: Option<i64>,
    cost: Option<i64>,
) -> Result<(), sqlx::Error> {
    let id = Uuid::new_v4();
    let ext = if source == "agent" {
        format!("agent:{id}")
    } else {
        format!("{source}-{id}")
    };
    sqlx::query(
        "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, conversation_ref, \
            conversation_id, origin_turn_id, description, deadline_at, budget_tokens, budget_cost_microusd) \
         VALUES ($8, $1, 'echo', $2, $2, $3, $4, 'c1', $5, 't', 'd', now() + interval '1 hour', $6, $7)",
    )
    .bind(source)
    .bind(ext)
    .bind(w.principal.0)
    .bind(&w.channel)
    .bind(w.conv.0)
    .bind(tokens)
    .bind(cost)
    .bind(id)
    .execute(pool)
    .await
    .map(|_| ())
}

fn constraint(e: sqlx::Error) -> String {
    e.as_database_error()
        .and_then(|d| d.constraint())
        .unwrap_or("")
        .to_string()
}

#[tokio::test]
async fn migration_0128_adds_the_columns_and_checks() {
    let w = world().await;
    let cols: Vec<(String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT column_name, data_type, is_nullable, column_default FROM information_schema.columns \
         WHERE table_name = 'task' AND column_name IN ('budget_tokens','budget_cost_microusd','spent_tokens','spent_cost_microusd') \
         ORDER BY column_name",
    )
    .fetch_all(&w.pool)
    .await
    .unwrap();
    assert_eq!(cols.len(), 4);
    for (name, ty, nullable, default) in &cols {
        assert_eq!(ty, "bigint", "{name}");
        if name.starts_with("budget") {
            assert_eq!(nullable, "YES", "{name}");
            assert!(default.is_none(), "{name}");
        } else {
            assert_eq!(nullable, "NO", "{name}");
            assert_eq!(default.as_deref(), Some("0"), "{name}");
        }
    }
    assert_eq!(
        constraint(
            raw_insert(&w.pool, &w, "capability", Some(0), None)
                .await
                .unwrap_err()
        ),
        "task_budget_tokens_range"
    );
    assert_eq!(
        constraint(
            raw_insert(&w.pool, &w, "capability", Some(MAX_BUDGET_VALUE + 1), None)
                .await
                .unwrap_err()
        ),
        "task_budget_tokens_range"
    );
    assert_eq!(
        constraint(
            raw_insert(&w.pool, &w, "capability", None, Some(0))
                .await
                .unwrap_err()
        ),
        "task_budget_cost_range"
    );
    assert_eq!(
        constraint(
            raw_insert(&w.pool, &w, "capability", None, Some(MAX_BUDGET_VALUE + 1))
                .await
                .unwrap_err()
        ),
        "task_budget_cost_range"
    );
    for source in ["job", "agent"] {
        assert_eq!(
            constraint(
                raw_insert(&w.pool, &w, source, Some(5), None)
                    .await
                    .unwrap_err()
            ),
            "task_budget_capability_only",
            "{source}"
        );
    }
    raw_insert(&w.pool, &w, "capability", Some(MAX_BUDGET_VALUE), Some(1))
        .await
        .unwrap();
}

#[tokio::test]
async fn create_task_writes_the_given_budget_in_the_insert() {
    let w = world().await;
    let r = created(&w, "a", both(1000, 2000)).await;
    assert_eq!(
        (r.budget_tokens, r.budget_cost_microusd),
        (Some(1000), Some(2000))
    );
    let r = created(
        &w,
        "b",
        Some(TaskBudgetValues {
            tokens: Some(7),
            cost_microusd: None,
        }),
    )
    .await;
    assert_eq!((r.budget_tokens, r.budget_cost_microusd), (Some(7), None));
    let r = created(
        &w,
        "c",
        Some(TaskBudgetValues {
            tokens: None,
            cost_microusd: Some(9),
        }),
    )
    .await;
    assert_eq!((r.budget_tokens, r.budget_cost_microusd), (None, Some(9)));
    let r = created(&w, "d", None).await;
    assert_eq!((r.budget_tokens, r.budget_cost_microusd), (None, None));
}

#[tokio::test]
async fn a_budget_with_a_non_capability_source_is_an_error_before_any_write() {
    let w = world().await;
    let id = Uuid::new_v4();
    let ext = format!("agent:{id}");
    let mut n = nt(&w, &ext, both(10, 10));
    n.source = "agent";
    n.id = Some(id);
    n.global_cap = Some(10);
    assert!(task::create_task(&w.pool, &n).await.is_err());
    let mut j = nt(&w, "job-1", both(10, 10));
    j.source = "job";
    j.id = Some(Uuid::new_v4());
    j.global_cap = Some(10);
    assert!(task::create_task(&w.pool, &j).await.is_err());
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM task")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(n, 0);
}

#[tokio::test]
async fn a_replayed_create_returns_the_first_rows_budget() {
    let w = world().await;
    let first = created(&w, "same", both(100, 200)).await;
    match task::create_task(&w.pool, &nt(&w, "same", both(5, 6)))
        .await
        .unwrap()
    {
        CreateOutcome::Existing(row) => {
            assert_eq!(row.id, first.id);
            assert_eq!(
                (row.budget_tokens, row.budget_cost_microusd),
                (Some(100), Some(200))
            );
        }
        other => panic!("expected Existing, got {other:?}"),
    }
}

#[tokio::test]
async fn new_rows_start_with_zero_spend() {
    let w = world().await;
    for (i, b) in [both(1, 1), None].into_iter().enumerate() {
        let r = created(&w, &format!("z{i}"), b).await;
        assert_eq!((r.spent_tokens, r.spent_cost_microusd), (0, 0));
    }
}

#[tokio::test]
async fn read_spend_returns_the_row_in_one_read_and_none_for_a_missing_id() {
    let w = world().await;
    let r = created(&w, "r", both(100, 200)).await;
    task_budget::add_spend(&w.pool, r.id.0, 30, 40)
        .await
        .unwrap();
    let s = task_budget::read_spend(&w.pool, r.id.0)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            s.budget_tokens,
            s.budget_cost_microusd,
            s.spent_tokens,
            s.spent_cost_microusd
        ),
        (Some(100), Some(200), 30, 40)
    );
    assert!(task_budget::read_spend(&w.pool, Uuid::new_v4())
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn add_spend_is_exact_under_fifty_concurrent_adds() {
    let w = world().await;
    let r = created(&w, "c", both(1_000_000, 1_000_000)).await;
    let mut set = tokio::task::JoinSet::new();
    for i in 0..50i64 {
        let pool = w.pool.clone();
        let id = r.id.0;
        set.spawn(async move {
            task_budget::add_spend(&pool, id, i + 1, 2 * (i + 1))
                .await
                .unwrap()
        });
    }
    while let Some(n) = set.join_next().await {
        assert_eq!(n.unwrap(), 1);
    }
    let s = task_budget::read_spend(&w.pool, r.id.0)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((s.spent_tokens, s.spent_cost_microusd), (1275, 2550));
}

#[tokio::test]
async fn add_spend_on_a_deleted_task_affects_no_row_and_is_ok() {
    let w = world().await;
    let r = created(&w, "d", both(5, 5)).await;
    sqlx::query("DELETE FROM task WHERE id = $1")
        .bind(r.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        task_budget::add_spend(&w.pool, r.id.0, 1, 1).await.unwrap(),
        0
    );
}

#[tokio::test]
async fn running_task_reports_budgeted() {
    let w = world().await;
    let b = created(
        &w,
        "b",
        Some(TaskBudgetValues {
            tokens: None,
            cost_microusd: Some(5),
        }),
    )
    .await;
    let u = created(&w, "u", None).await;
    assert!(
        task::running_task(&w.pool, b.id)
            .await
            .unwrap()
            .unwrap()
            .budgeted
    );
    assert!(
        !task::running_task(&w.pool, u.id)
            .await
            .unwrap()
            .unwrap()
            .budgeted
    );
}

/// A raw INSERT of a running `source = 'agent'` task, optionally the child of `parent` (a run a capability started under its task).
async fn agent_task(w: &World, parent: Option<Uuid>) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, conversation_ref, \
            conversation_id, origin_turn_id, description, deadline_at, parent_task_id) \
         VALUES ($1, 'agent', 'general', $2, $2, $3, $4, 'c1', $5, 't', 'run', now() + interval '1 hour', $6)",
    )
    .bind(id)
    .bind(format!("agent:{id}"))
    .bind(w.principal.0)
    .bind(&w.channel)
    .bind(w.conv.0)
    .bind(parent)
    .execute(&w.pool)
    .await
    .unwrap();
    id
}

#[tokio::test]
async fn scope_and_budget_root_of_reads_both_in_one_query() {
    let w = world().await;
    let tokens_only = Some(TaskBudgetValues {
        tokens: Some(5),
        cost_microusd: None,
    });
    let cost_only = Some(TaskBudgetValues {
        tokens: None,
        cost_microusd: Some(5),
    });
    // A task with no parent is its own scope; it is the root exactly when it carries either ceiling.
    for (i, budget) in [both(5, 5), tokens_only, cost_only].into_iter().enumerate() {
        let b = created(&w, &format!("sb{i}"), budget).await;
        assert_eq!(
            task_budget::scope_and_budget_root_of(&w.pool, b.id.0)
                .await
                .unwrap(),
            Some((b.id.0, Some(b.id.0))),
            "{budget:?}"
        );
    }
    let u = created(&w, "su", None).await;
    assert_eq!(
        task_budget::scope_and_budget_root_of(&w.pool, u.id.0)
            .await
            .unwrap(),
        Some((u.id.0, None))
    );
    assert_eq!(
        task_budget::scope_and_budget_root_of(&w.pool, Uuid::new_v4())
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn a_child_run_takes_its_scope_and_budget_root_from_its_parent() {
    let w = world().await;
    // The production case: the task of a run a capability started. Its own row never carries a ceiling; its parent's decides.
    let budgeted = created(&w, "parent-b", both(5, 5)).await;
    let child = agent_task(&w, Some(budgeted.id.0)).await;
    assert_eq!(
        task_budget::scope_and_budget_root_of(&w.pool, child)
            .await
            .unwrap(),
        Some((budgeted.id.0, Some(budgeted.id.0)))
    );
    let plain = created(&w, "parent-u", None).await;
    let child = agent_task(&w, Some(plain.id.0)).await;
    assert_eq!(
        task_budget::scope_and_budget_root_of(&w.pool, child)
            .await
            .unwrap(),
        Some((plain.id.0, None)),
        "the scope is still the parent; no ceiling, no root"
    );
    // A run with no parent task is its own scope and never a root.
    let lone = agent_task(&w, None).await;
    assert_eq!(
        task_budget::scope_and_budget_root_of(&w.pool, lone)
            .await
            .unwrap(),
        Some((lone, None))
    );
}

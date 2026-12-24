//! The target scope of a capability-started background run (docs/specs/2026-12-24-v2-task-target-scope.md TS5 to TS9, section 6):
//! the start body, the store outcomes as HTTP answers, the audit row, the run view and the start metric.

mod common;

use common::cbr_world::*;
use kubeclaw_broker::TargetScope;
use kubeclaw_coordinator::turn::agent::capability_bg::BackgroundRunOutcome;
use serde_json::{json, Value};
use uuid::Uuid;

/// The start counter is process-global: every test of this file that starts a run holds this, so a delta is its own.
static METRICS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn scope_a() -> Value {
    json!({"targets": [{"host": "api.example.test"}]})
}

/// The same scope as `scope_a`, spelt differently (upper case, a trailing dot, the default ports written out of order).
fn scope_a_respelt() -> Value {
    json!({"targets": [{"host": "API.example.test.", "ports": [443, 80]}]})
}

fn scope_b() -> Value {
    json!({"targets": [{"host": "other.example.test", "ports": [8443]}]})
}

fn canonical(scope: &Value) -> Value {
    TargetScope::parse(scope).unwrap().canonical_json()
}

fn body_with(scope: &Value) -> Value {
    let mut body = bg_body();
    body["target_scope"] = scope.clone();
    body
}

/// The view member a scope shows as, for the root task `root`.
fn shown(scope: &Value, root: Uuid) -> Value {
    let mut v = canonical(scope);
    v["task_id"] = json!(root);
    v
}

fn starts(outcome: &str) -> f64 {
    let line = format!("kubeclaw_target_scope_starts_total{{outcome=\"{outcome}\"}} ");
    kubeclaw_coordinator::metrics::render_all()
        .lines()
        .find_map(|l| l.strip_prefix(line.as_str()))
        .unwrap_or_else(|| panic!("the family renders {outcome}"))
        .trim()
        .parse()
        .unwrap()
}

async fn nested_calls(w: &W) -> i32 {
    sqlx::query_scalar("SELECT nested_calls FROM task WHERE id = $1")
        .bind(w.parent.id.0)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

async fn scope_rows(w: &W, task: Uuid) -> Vec<String> {
    sqlx::query_scalar("SELECT reason FROM authz_audit WHERE resource = $1 AND reason LIKE 'target scope set%' ORDER BY id")
        .bind(format!("task:{task}"))
        .fetch_all(&w.pool)
        .await
        .unwrap()
}

/// `(target_scope, target_scope_root)` of a task row, as stored.
async fn stored(w: &W, task: Uuid) -> (Option<Value>, Option<Uuid>) {
    sqlx::query_as("SELECT target_scope, target_scope_root FROM task WHERE id = $1")
        .bind(task)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

fn id_of(v: &Value) -> Uuid {
    v["id"].as_str().unwrap().parse().unwrap()
}

#[tokio::test]
async fn capability_started_run_with_a_scope_stores_it_and_echoes_it() {
    let _m = METRICS.lock().await;
    let (w, h) = http_world().await;
    let set_before = starts("set");
    let (status, v) = h
        .post(&h.token(&w), Some("k1"), &body_with(&scope_a()))
        .await;
    assert_eq!(status, 202, "{v}");
    let expected = shown(&scope_a(), w.parent.id.0);
    assert_eq!(v["target_scope"], expected, "{v}");
    let id = id_of(&v);
    // The replay (200), the read route and the list item all carry it.
    let (status, replay) = h
        .post(&h.token(&w), Some("k1"), &body_with(&scope_a()))
        .await;
    assert_eq!(
        (status, &replay["target_scope"]),
        (200, &expected),
        "{replay}"
    );
    let (status, _, got) = get_run(&w, &h, &run_path(id)).await;
    assert_eq!((status, &got["target_scope"]), (200, &expected), "{got}");
    let (status, _, list) = call(&h, "GET", "/v1/agent-runs", &h.token(&w), None).await;
    assert_eq!(
        (status, &list["items"][0]["target_scope"]),
        (200, &expected),
        "{list}"
    );
    // The row of the child and the root: the root is the parent, which carries the scope too.
    let canon = canonical(&scope_a());
    assert_eq!(
        stored(&w, id).await,
        (Some(canon.clone()), Some(w.parent.id.0))
    );
    assert_eq!(
        stored(&w, w.parent.id.0).await,
        (Some(canon), Some(w.parent.id.0))
    );
    // One audit row for the set, on the task whose scope it is; the replay wrote none.
    let hash = TargetScope::parse(&scope_a()).unwrap().hash12();
    assert_eq!(
        scope_rows(&w, w.parent.id.0).await,
        vec![format!("target scope set: 1 targets, {hash}")]
    );
    assert_eq!(starts("set") - set_before, 1.0);
}

#[tokio::test]
async fn second_run_without_a_scope_inherits() {
    let _m = METRICS.lock().await;
    let (w, h) = http_world().await;
    let (set, inherited) = (starts("set"), starts("inherited"));
    let (status, first) = h.post(&h.token(&w), None, &body_with(&scope_a())).await;
    assert_eq!(status, 202, "{first}");
    let (status, second) = h.start(&w, None).await;
    assert_eq!(status, 202, "{second}");
    assert_eq!(
        second["target_scope"],
        shown(&scope_a(), w.parent.id.0),
        "{second}"
    );
    // An equal scope re-sent, differently spelt, is accepted too and shows the same scope.
    let (status, third) = h
        .post(&h.token(&w), None, &body_with(&scope_a_respelt()))
        .await;
    assert_eq!(status, 202, "{third}");
    assert_eq!(third["target_scope"], second["target_scope"], "{third}");
    assert_eq!(
        (starts("set") - set, starts("inherited") - inherited),
        (1.0, 2.0)
    );
    // Only the first start set the scope.
    assert_eq!(scope_rows(&w, w.parent.id.0).await.len(), 1);
}

#[tokio::test]
async fn capability_started_children_carry_the_roots_scope() {
    let _m = METRICS.lock().await;
    let (w, h) = http_world().await;
    let canon = canonical(&scope_a());
    let mut ids = Vec::new();
    for body in [
        body_with(&scope_a()),
        bg_body(),
        body_with(&scope_a_respelt()),
    ] {
        let (status, v) = h.post(&h.token(&w), None, &body).await;
        assert_eq!(status, 202, "{v}");
        ids.push(id_of(&v));
    }
    assert_eq!(ids.len(), 3);
    for id in ids {
        // The first run and every later one of the engagement carry both columns, copied from the root.
        assert_eq!(
            stored(&w, id).await,
            (Some(canon.clone()), Some(w.parent.id.0)),
            "{id}"
        );
    }
    // An unscoped task's children carry nothing.
    let (w2, h2) = http_world().await;
    let (status, v) = h2.start(&w2, None).await;
    assert_eq!(status, 202, "{v}");
    assert_eq!(v["target_scope"], Value::Null);
    assert_eq!(stored(&w2, id_of(&v)).await, (None, None));
}

#[tokio::test]
async fn an_unscoped_run_shows_a_null_scope_and_counts_unscoped() {
    let _m = METRICS.lock().await;
    let (w, h) = http_world().await;
    let before = starts("unscoped");
    let (status, v) = h.start(&w, None).await;
    assert_eq!(status, 202, "{v}");
    assert_eq!(v["target_scope"], Value::Null, "{v}");
    assert_eq!(starts("unscoped") - before, 1.0);
    assert!(scope_rows(&w, w.parent.id.0).await.is_empty());
}

#[tokio::test]
async fn a_scoped_entry_without_a_scope_is_400_target_scope_required() {
    let _m = METRICS.lock().await;
    let (w, h) = http_world().await;
    set_uses(
        &w,
        json!({"tasks": true, "agents": [{"profile": "general", "scoped": true}]}),
    )
    .await;
    let before = starts("required");
    let nested = nested_calls(&w).await;
    let (status, v) = h.start(&w, None).await;
    assert_eq!(status, 400, "{v}");
    assert_eq!(
        v["error"]["message"],
        "target_scope_required: this capability's runs need a target_scope and the task has none"
    );
    // Nothing written or spent, one deny row.
    assert_eq!(
        (agent_tasks(&w.pool).await, run_rows(&w.pool).await),
        (0, 0)
    );
    assert_eq!(nested_calls(&w).await, nested);
    let denied: Vec<_> = denies(&w)
        .await
        .into_iter()
        .filter(|(_, r)| r == "target_scope_required")
        .collect();
    assert_eq!(denied.len(), 1, "{denied:?}");
    assert_eq!(starts("required") - before, 1.0);
    // With a scope the same entry starts.
    let (status, v) = h.post(&h.token(&w), None, &body_with(&scope_a())).await;
    assert_eq!(status, 202, "{v}");
    // And a later start without one inherits.
    let (status, v) = h.start(&w, None).await;
    assert_eq!(status, 202, "{v}");
}

#[tokio::test]
async fn a_different_scope_is_409_target_scope_conflict() {
    let _m = METRICS.lock().await;
    let (w, h) = http_world().await;
    let (status, v) = h.post(&h.token(&w), None, &body_with(&scope_a())).await;
    assert_eq!(status, 202, "{v}");
    let (before, nested) = (starts("conflict"), nested_calls(&w).await);
    let (status, v) = h.post(&h.token(&w), None, &body_with(&scope_b())).await;
    assert_eq!(status, 409, "{v}");
    assert_eq!(
        v["error"]["message"],
        "target_scope_conflict: the task already has a different target scope; send the same scope or none"
    );
    assert_eq!(
        (run_rows(&w.pool).await, nested_calls(&w).await),
        (1, nested)
    );
    assert_eq!(starts("conflict") - before, 1.0);
}

#[tokio::test]
async fn a_scope_after_an_unscoped_run_is_409_target_scope_too_late() {
    let _m = METRICS.lock().await;
    let (w, h) = http_world().await;
    let (status, v) = h.start(&w, None).await;
    assert_eq!(status, 202, "{v}");
    let (before, nested) = (starts("too_late"), nested_calls(&w).await);
    let (status, v) = h.post(&h.token(&w), None, &body_with(&scope_a())).await;
    assert_eq!(status, 409, "{v}");
    assert_eq!(
        v["error"]["message"],
        "target_scope_too_late: the task already started a run without a target scope; a scope cannot be added now"
    );
    assert_eq!(
        (run_rows(&w.pool).await, nested_calls(&w).await),
        (1, nested)
    );
    assert_eq!(
        stored(&w, w.parent.id.0).await,
        (None, None),
        "a refusal sets nothing"
    );
    assert_eq!(starts("too_late") - before, 1.0);
}

#[tokio::test]
async fn scope_in_a_foreground_body_is_a_400() {
    let _m = METRICS.lock().await;
    let (w, h) = http_world().await;
    let token = turn_token(&w, &h, "capability:echo", None).await;
    let body = json!({"profile": "general", "task": "scan", "target_scope": scope_a()});
    let (status, v) = h.post(&token, None, &body).await;
    assert_eq!(status, 400, "{v}");
    assert_eq!(
        v["error"]["message"],
        "invalid_request_error: target_scope needs background: true"
    );
    // `background: false` says the same.
    let mut body = body;
    body["background"] = json!(false);
    let (status, v) = h.post(&token, None, &body).await;
    assert_eq!(
        (status, code(&v).as_str()),
        (400, "invalid_request_error"),
        "{v}"
    );
    assert_eq!(run_rows(&w.pool).await, 0);
}

#[tokio::test]
async fn an_invalid_scope_is_400_before_any_start() {
    let _m = METRICS.lock().await;
    let (w, h) = http_world().await;
    let nested = nested_calls(&w).await;
    for bad in [
        json!({"targets": []}),
        json!({"targets": [{"host": "*.com"}]}),
        json!({"targets": [{"cidr": "10.0.0.0/7"}]}),
        json!(null),
        json!({"targets": [{"host": "a.example.test"}], "extra": 1}),
    ] {
        let before = starts("invalid");
        let (status, v) = h.post(&h.token(&w), None, &body_with(&bad)).await;
        assert_eq!(status, 400, "{bad}: {v}");
        let text = TargetScope::parse(&bad)
            .expect_err("the fixture is invalid")
            .to_string();
        assert_eq!(
            v["error"]["message"],
            format!("target_scope_invalid: {text}"),
            "{bad}"
        );
        assert_eq!(starts("invalid") - before, 1.0);
    }
    assert_eq!(
        (
            agent_tasks(&w.pool).await,
            run_rows(&w.pool).await,
            nested_calls(&w).await
        ),
        (0, 0, nested)
    );
    let denied = denies(&w)
        .await
        .into_iter()
        .filter(|(_, r)| r == "target_scope_invalid")
        .count();
    assert!(denied >= 1, "a deny row names the refusal");
}

#[tokio::test]
async fn a_replay_with_another_body_returns_the_first_scope() {
    let _m = METRICS.lock().await;
    let (w, h) = http_world().await;
    let (status, first) = h
        .post(&h.token(&w), Some("same"), &body_with(&scope_a()))
        .await;
    assert_eq!(status, 202, "{first}");
    let (set, conflict) = (starts("set"), starts("conflict"));
    // The key's first answer wins: another scope, or none, replays the first run and its scope; nothing is compared or counted.
    for body in [body_with(&scope_b()), bg_body()] {
        let (status, replay) = h.post(&h.token(&w), Some("same"), &body).await;
        assert_eq!(status, 200, "{replay}");
        assert_eq!(replay["id"], first["id"]);
        assert_eq!(
            replay["target_scope"],
            shown(&scope_a(), w.parent.id.0),
            "{replay}"
        );
    }
    assert_eq!(
        (starts("set") - set, starts("conflict") - conflict),
        (0.0, 0.0)
    );
    assert_eq!(run_rows(&w.pool).await, 1);
}

#[tokio::test]
async fn another_task_or_user_cannot_see_the_run_or_its_scope() {
    let _m = METRICS.lock().await;
    let (w, h) = http_world().await;
    let (status, v) = h.post(&h.token(&w), None, &body_with(&scope_a())).await;
    assert_eq!(status, 202, "{v}");
    let id = id_of(&v);
    // Another running task of the same capability and user: its token reads no run of this one, in a read or a list.
    let sibling = common::running_task(&w.pool, w.alice, "c1", "parent-2").await;
    let sibling_token = common::task_token(&h.ring, &sibling, "echo", 0);
    let (status, _, got) = call(&h, "GET", &run_path(id), &sibling_token, None).await;
    assert_eq!(status, 404, "{got}");
    assert!(
        !got.to_string().contains("example.test"),
        "the refusal never names the scope: {got}"
    );
    let (status, _, list) = call(&h, "GET", "/v1/agent-runs", &sibling_token, None).await;
    assert_eq!(
        (status, list["items"].as_array().map(Vec::len)),
        (200, Some(0)),
        "{list}"
    );
    // The sibling starts its own run unscoped: the other task's scope is not inherited.
    let (status, own) = h.post(&sibling_token, None, &bg_body()).await;
    assert_eq!(status, 202, "{own}");
    assert_eq!(own["target_scope"], Value::Null, "{own}");
    // Another user's task of the same capability: the same.
    let bob = common::insert_user(&w.pool, "bob").await;
    let bobs = common::running_task(&w.pool, bob, "c-bob", "bob-parent").await;
    let bob_token = common::task_token(&h.ring, &bobs, "echo", 0);
    let (status, _, got) = call(&h, "GET", &run_path(id), &bob_token, None).await;
    assert_eq!(status, 404, "{got}");
    let (status, _, list) = call(&h, "GET", "/v1/agent-runs", &bob_token, None).await;
    assert_eq!(
        (status, list["items"].as_array().map(Vec::len)),
        (200, Some(0)),
        "{list}"
    );
    // The store read behind every view agrees.
    let pool = &w.pool;
    assert!(
        kubeclaw_store::agent_run::child_run_owned(pool, id, sibling.id.0, w.alice.0)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        kubeclaw_store::agent_run::child_run_owned(pool, id, w.parent.id.0, bob.0)
            .await
            .unwrap()
            .is_none()
    );
}

/// While a trigger moves the new run to another owner right after the start's audit row, the read-back by its owner finds nothing and
/// the start answers from the insert's inputs: that view must still carry the scope the child row holds.
#[tokio::test]
async fn the_fallback_view_reads_the_stored_scope() {
    let _m = METRICS.lock().await;
    let w = world(vec![]).await;
    let bob = common::insert_user(&w.pool, "bob").await;
    sqlx::raw_sql(&format!(
        "CREATE FUNCTION move_new_run() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
           UPDATE agent_run SET principal = '{}' WHERE id = substr(NEW.resource, 6)::uuid; RETURN NEW; END $$; \
         CREATE TRIGGER move_new_run AFTER INSERT ON authz_audit FOR EACH ROW WHEN (NEW.reason = 'task created') \
           EXECUTE FUNCTION move_new_run();",
        bob.0
    ))
    .execute(&w.pool)
    .await
    .unwrap();
    let canon = canonical(&scope_a());
    // The run that sets the scope, then one that inherits it.
    for sent in [Some(&scope_a()), None] {
        let mut req = request(&w, "scan");
        req.target_scope = sent.map(|s| TargetScope::parse(s).unwrap());
        let child = started(start(&w, req).await);
        let owner: Uuid = sqlx::query_scalar("SELECT principal FROM agent_run WHERE id = $1")
            .bind(child.run.row.id)
            .fetch_one(&w.pool)
            .await
            .unwrap();
        assert_eq!(
            owner, bob.0,
            "the read-back by the owner found nothing, so this is the fallback view"
        );
        assert_eq!(child.target_scope, Some((w.parent.id.0, canon.clone())));
    }
}

#[tokio::test]
async fn the_launcher_maps_the_three_store_outcomes() {
    let _m = METRICS.lock().await;
    let w = world(vec![]).await;
    let scope = |v: &Value| Some(TargetScope::parse(v).unwrap());
    let mut required = request(&w, "scan");
    required.scope_required = true;
    assert!(matches!(
        start(&w, required).await,
        BackgroundRunOutcome::TargetScopeRequired
    ));
    let mut first = request(&w, "scan");
    first.target_scope = scope(&scope_a());
    started(start(&w, first).await);
    let mut other = request(&w, "scan");
    other.target_scope = scope(&scope_b());
    assert!(matches!(
        start(&w, other).await,
        BackgroundRunOutcome::TargetScopeConflict
    ));
    // An unscoped parent that already ran a child: a new scope is too late.
    let w2 = world(vec![]).await;
    started(start(&w2, request(&w2, "scan")).await);
    let mut late = request(&w2, "scan");
    late.target_scope = scope(&scope_a());
    assert!(matches!(
        start(&w2, late).await,
        BackgroundRunOutcome::TargetScopeTooLate
    ));
}

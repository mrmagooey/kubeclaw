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

/// A world and gateway whose per-task network policy gate is `enabled` with the single deny range `deny` and an allow-list that
/// covers the whole `10.0.0.0/8` the fixtures use.
async fn deny_http(enabled: bool, deny: &str) -> (W, Http) {
    ranges_http(enabled, deny, &["10.0.0.0/8"]).await
}

/// A world and gateway whose gate is `enabled` with the single deny range `deny` and the allow-list `allow`.
async fn ranges_http(enabled: bool, deny: &str, allow: &[&str]) -> (W, Http) {
    let w = world_opts(Opts {
        task_network_policies: Some(kubeclaw_coordinator::turn::control::TaskNetworkPolicies {
            enabled,
            deny: vec![deny.parse().unwrap()],
            allow: allow.iter().map(|a| a.parse().unwrap()).collect(),
        }),
        ..Opts::default()
    })
    .await;
    let control = w.deps.turn_control.clone();
    let h = serve(
        &w,
        move |s| {
            s.set_turn_control(control);
            s
        },
        true,
    )
    .await;
    (w, h)
}

fn cidr_scope(cidr: &str) -> Value {
    json!({"targets": [{"host": "api.example.test"}, {"cidr": cidr}]})
}

const DENY_TEXT: &str = "target_scope_invalid: cidr target 10.1.0.0/16 lies inside a range the operator keeps out of task scopes";

#[tokio::test]
async fn gate_on_refuses_a_cidr_target_inside_a_deny_range_at_start() {
    let _m = METRICS.lock().await;
    // A wider deny range and an equal one both refuse; the text names the target, not a position.
    for deny in ["10.0.0.0/8", "10.1.0.0/16"] {
        let (w, h) = deny_http(true, deny).await;
        let before = starts("invalid");
        let (status, v) = h
            .post(&h.token(&w), None, &body_with(&cidr_scope("10.1.0.0/16")))
            .await;
        assert_eq!(status, 400, "{deny}: {v}");
        assert_eq!(v["error"]["message"], DENY_TEXT, "{deny}");
        assert_eq!(starts("invalid") - before, 1.0);
        assert!(denies(&w)
            .await
            .iter()
            .any(|(_, r)| r == "target_scope_invalid"));
    }
}

const NOT_ALLOWED_TEXT: &str = "target_scope_invalid: cidr target 10.1.0.0/16 is not inside a range the operator allows for task scopes";

#[tokio::test]
async fn a_cidr_target_outside_the_allow_list_is_refused_at_the_start() {
    let _m = METRICS.lock().await;
    // A neighbouring range, a narrower range and a range of the other family cover nothing of the target.
    for allow in [&["10.2.0.0/16"][..], &["10.1.0.0/24"][..], &["::/0"][..]] {
        let (w, h) = ranges_http(true, "169.254.0.0/16", allow).await;
        let nested = nested_calls(&w).await;
        let before = starts("invalid");
        let (status, v) = h
            .post(&h.token(&w), None, &body_with(&cidr_scope("10.1.0.0/16")))
            .await;
        assert_eq!(status, 400, "{allow:?}: {v}");
        assert_eq!(code(&v), "target_scope_invalid", "{v}");
        assert_eq!(v["error"]["message"], NOT_ALLOWED_TEXT, "{allow:?}");
        assert_eq!(starts("invalid") - before, 1.0);
        assert!(denies(&w)
            .await
            .iter()
            .any(|(_, r)| r == "target_scope_invalid"));
        // Nothing is stored: no task row, no run row, no scope on the parent.
        assert_eq!(
            (
                agent_tasks(&w.pool).await,
                run_rows(&w.pool).await,
                nested_calls(&w).await
            ),
            (0, 0, nested)
        );
        assert_eq!(stored(&w, w.parent.id.0).await, (None, None));
    }
    // Control: the same scope with the range listed (equal, or a wider one) starts.
    for allow in [&["10.1.0.0/16"][..], &["10.0.0.0/8"][..]] {
        let (w, h) = ranges_http(true, "169.254.0.0/16", allow).await;
        let (status, v) = h
            .post(&h.token(&w), None, &body_with(&cidr_scope("10.1.0.0/16")))
            .await;
        assert_eq!(status, 202, "{allow:?}: {v}");
    }
}

#[tokio::test]
async fn an_empty_allow_list_refuses_every_cidr_target() {
    let _m = METRICS.lock().await;
    let (w, h) = ranges_http(true, "169.254.0.0/16", &[]).await;
    let (status, v) = h
        .post(&h.token(&w), None, &body_with(&cidr_scope("10.1.0.0/16")))
        .await;
    assert_eq!(status, 400, "{v}");
    assert_eq!(v["error"]["message"], NOT_ALLOWED_TEXT);
}

#[tokio::test]
async fn a_host_only_scope_ignores_the_allow_list() {
    let _m = METRICS.lock().await;
    let (w, h) = ranges_http(true, "169.254.0.0/16", &[]).await;
    let (status, v) = h
        .post(
            &h.token(&w),
            None,
            &body_with(&json!({"targets": [{"host": "api.example.test"}]})),
        )
        .await;
    assert_eq!(status, 202, "{v}");
}

#[tokio::test]
async fn a_denied_target_keeps_its_own_text() {
    let _m = METRICS.lock().await;
    // Inside a deny range and outside the allow-list: the deny text, not the allow text.
    let (w, h) = ranges_http(true, "10.0.0.0/8", &[]).await;
    let (status, v) = h
        .post(&h.token(&w), None, &body_with(&cidr_scope("10.1.0.0/16")))
        .await;
    assert_eq!(status, 400, "{v}");
    assert_eq!(v["error"]["message"], DENY_TEXT);
}

#[tokio::test]
async fn gate_off_ignores_the_allow_list() {
    let _m = METRICS.lock().await;
    let (w, h) = ranges_http(false, "169.254.0.0/16", &[]).await;
    let (status, v) = h
        .post(&h.token(&w), None, &body_with(&cidr_scope("10.1.0.0/16")))
        .await;
    assert_eq!(status, 202, "{v}");
}

#[tokio::test]
async fn gate_on_accepts_a_deny_range_strictly_inside_a_target() {
    let _m = METRICS.lock().await;
    let (w, h) = deny_http(true, "10.1.2.0/24").await;
    let (status, v) = h
        .post(&h.token(&w), None, &body_with(&cidr_scope("10.1.0.0/16")))
        .await;
    assert_eq!(status, 202, "{v}");
}

#[tokio::test]
async fn gate_off_checks_no_deny_range() {
    let _m = METRICS.lock().await;
    let (w, h) = deny_http(false, "10.0.0.0/8").await;
    let (status, v) = h
        .post(&h.token(&w), None, &body_with(&cidr_scope("10.1.0.0/16")))
        .await;
    assert_eq!(status, 202, "{v}");
}

#[tokio::test]
async fn the_refused_start_writes_no_row_and_spends_no_budget() {
    let _m = METRICS.lock().await;
    let (w, h) = deny_http(true, "10.0.0.0/8").await;
    let nested = nested_calls(&w).await;
    let (status, _) = h
        .post(&h.token(&w), None, &body_with(&cidr_scope("10.1.0.0/16")))
        .await;
    assert_eq!(status, 400);
    assert_eq!(
        (
            agent_tasks(&w.pool).await,
            run_rows(&w.pool).await,
            nested_calls(&w).await
        ),
        (0, 0, nested)
    );
    assert_eq!(stored(&w, w.parent.id.0).await, (None, None));
    assert!(scope_rows(&w, w.parent.id.0).await.is_empty());
}

#[tokio::test]
async fn inherit_without_a_body_scope_is_not_rechecked_at_start() {
    let _m = METRICS.lock().await;
    let (w, h) = deny_http(true, "10.0.0.0/8").await;
    let (status, v) = h.post(&h.token(&w), None, &bg_body()).await;
    assert_eq!(status, 202, "{v}");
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

// ---- the per-call scope claim and the scope-capable mint sites ----------------------------------------------------------------

mod calls {
    use super::*;
    use common::{grant_both, insert_background_tool, result_text, tool_call};
    use kubeclaw_broker::{ScopeClaim, ServicePosition, SvcDescriptor, SvcSecret};
    use kubeclaw_coordinator::capability::McpTool;
    use kubeclaw_coordinator::turn::{run_turn, TurnContext, TurnKind};
    use kubeclaw_coordinator::{CallResult, FakeCapability, FakeJobRunner, JobResult};
    use std::collections::HashMap;
    use std::sync::Arc;

    /// A running task started under the parent through the production inheritance (`NewTask.scope_from`): its own id, the parent's scope and root.
    async fn copy_task(w: &W, ext: &str) -> kubeclaw_store::task::TaskRow {
        use kubeclaw_store::task::{create_task, CreateOutcome, NewTask};
        let out = create_task(
            &w.pool,
            &NewTask {
                scope_from: Some(w.parent.id.0),
                budget: None,
                max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
                chain_depth: 0,
                source: "capability",
                id: None,
                global_cap: None,
                capability: "echo",
                external_id: ext,
                principal: w.alice,
                channel_instance: "chan-1",
                conversation_ref: "c1",
                conversation_id: w.conv.0,
                origin_turn_id: "turn-0",
                description: ext,
                deadline_seconds: 3600,
                refuse: None,
                origin_tool: None,
                parent: None,
            },
        )
        .await
        .unwrap();
        match out {
            CreateOutcome::Created(r) => r,
            other => panic!("{other:?}"),
        }
    }

    /// The gate state of a test world, with the deny ranges the operator would set.
    fn policies(enabled: bool) -> kubeclaw_coordinator::turn::control::TaskNetworkPolicies {
        kubeclaw_coordinator::turn::control::TaskNetworkPolicies {
            enabled,
            deny: vec!["169.254.0.0/16".parse().unwrap()],
            allow: Vec::new(),
        }
    }

    /// The refusal counters are process-global: every test that reads one holds this.
    static REFUSALS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    const GUARD_URL: &str = "http://guard.test/mcp";
    const LOOKUP_TEXT: &str =
        "This task's target scope could not be checked, so the call was not started.";
    const MINT_TEXT: &str =
        "The task's credentials are too large to issue, so the call was not started.";

    fn refused(reason: &str) -> f64 {
        let line = format!("kubeclaw_scoped_calls_refused_total{{reason=\"{reason}\"}} ");
        kubeclaw_coordinator::metrics::render_all()
            .lines()
            .find_map(|l| l.strip_prefix(line.as_str()))
            .unwrap_or_else(|| panic!("the family renders {reason}"))
            .trim()
            .parse()
            .unwrap()
    }

    fn ok_result() -> CallResult {
        CallResult {
            content: json!([{"type": "text", "text": "ok"}]),
            is_error: false,
            structured_content: None,
        }
    }

    /// A world whose model script is `events`, with tool `plain` (declaring `uses`) and a capability tool `echo__ping`.
    async fn world_for(
        events: Vec<Vec<kubeclaw_coordinator::llm::StreamEvent>>,
        jobs: Option<Arc<FakeJobRunner>>,
    ) -> W {
        world_held(events, jobs, 0).await
    }

    /// [`world_for`] whose model requests number `hold_from` and later wait for the gate.
    async fn world_held(
        events: Vec<Vec<kubeclaw_coordinator::llm::StreamEvent>>,
        jobs: Option<Arc<FakeJobRunner>>,
        hold_from: usize,
    ) -> W {
        world_held_gated(events, jobs, hold_from, None).await
    }

    /// [`world_held`] with the per-task network policy gate set (`None` leaves the deployment default, off).
    async fn world_held_gated(
        events: Vec<Vec<kubeclaw_coordinator::llm::StreamEvent>>,
        jobs: Option<Arc<FakeJobRunner>>,
        hold_from: usize,
        gate: Option<bool>,
    ) -> W {
        let ping = McpTool {
            name: "ping".into(),
            description: "d".into(),
            input_schema: json!({"type": "object"}),
            title: None,
            output_schema: None,
            annotations: None,
        };
        let cap = FakeCapability::new(
            vec![ping],
            HashMap::from([("ping".to_string(), ok_result())]),
        )
        .with_endpoint_answer(GUARD_URL, "kubeclaw.on_tool_call", ok_result(), None)
        .with_endpoint_answer(GUARD_URL, "kubeclaw.on_tool_result", ok_result(), None)
        .with_endpoint_answer(GUARD_URL, "kubeclaw.on_turn_post", ok_result(), None);
        let w = world_opts(Opts {
            events,
            cap: Some(cap),
            jobs,
            hold_from,
            task_network_policies: gate.map(policies),
            ..Opts::default()
        })
        .await;
        common::seed_capability(
            &w.pool,
            "guard",
            GUARD_URL,
            &[
                "kubeclaw.on_tool_call",
                "kubeclaw.on_tool_result",
                "kubeclaw.on_turn_post",
            ],
        )
        .await;
        // The guard declares `uses`, so each guard call carries a delegation.
        sqlx::query(
            "UPDATE capability_manifest SET uses = '{\"llm\": true}'::jsonb WHERE name = 'guard'",
        )
        .execute(&w.pool)
        .await
        .unwrap();
        grant_both(&w.pool, &w.alice, "chan-1", "capability:guard").await;
        sqlx::query(
            "UPDATE tool_manifest SET uses = '{\"llm\": true}'::jsonb WHERE name = 'plain'",
        )
        .execute(&w.pool)
        .await
        .unwrap();
        grant_both(&w.pool, &w.alice, "chan-1", "capability:echo").await;
        w
    }

    /// Binds `scope` to the world's parent task (the root of the engagement).
    async fn scope_the_parent(w: &W, scope: &Value) {
        sqlx::query("UPDATE task SET target_scope = $2, target_scope_root = id WHERE id = $1")
            .bind(w.parent.id.0)
            .bind(canonical(scope))
            .execute(&w.pool)
            .await
            .unwrap();
    }

    /// The context of a background run of the parent's engagement.
    async fn run_ctx(w: &W) -> TurnContext {
        run_ctx_with(w, false).await
    }

    /// [`run_ctx`] of a run whose approvals are reachable (`user_present`), which is what offers `kubeclaw/sandbox_exec`.
    async fn run_ctx_with(w: &W, user_present: bool) -> TurnContext {
        let mut ctx = common::turn_ctx(&w.pool, w.alice, "chan-1", "c1").await;
        ctx.kind = TurnKind::AgentRun {
            run: Uuid::new_v4(),
            user_present,
            depth: 0,
            nest: false,
            scope_task: Some(w.parent.id.0),
            budget_root: None,
        };
        ctx
    }

    async fn drive(w: &W, ctx: TurnContext) {
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            run_turn(&w.deps, ctx, Some("go".into()), Vec::new()),
        )
        .await
        .expect("the turn must not hang")
        .expect("the turn itself must not error");
    }

    fn scoped_of(claim: &ScopeClaim, root: Uuid, scope: &Value) {
        match claim {
            ScopeClaim::Scoped { root: r, scope: s } => {
                assert_eq!(*r, root);
                assert_eq!(s.canonical_json(), canonical(scope));
            }
            ScopeClaim::Unscoped => panic!("expected a scoped claim"),
        }
    }

    fn delegation_scope(w: &W, token: &str) -> ScopeClaim {
        w.deps
            .keyring
            .as_ref()
            .unwrap()
            .verify_delegation(token)
            .expect("the delegation verifies")
            .scope
    }

    #[tokio::test]
    async fn foreground_job_token_is_scoped() {
        let w = world_for(
            vec![tool_call("c1", "plain", json!({})), reply("done")],
            None,
        )
        .await;
        scope_the_parent(&w, &scope_a()).await;
        drive(&w, run_ctx(&w).await).await;
        let seen = w.jobs.scopes_for("plain");
        assert_eq!(seen.len(), 1, "{seen:?}");
        scoped_of(&seen[0], w.parent.id.0, &scope_a());
        // The tool's delegation is the scoped type with the same root and targets.
        let token = w
            .jobs
            .delegations_for("plain")
            .remove(0)
            .expect("a `uses` tool gets a delegation");
        scoped_of(&delegation_scope(&w, &token), w.parent.id.0, &scope_a());
    }

    #[tokio::test]
    async fn background_job_token_is_scoped() {
        let w = world_for(vec![tool_call("c1", "bg", json!({})), reply("done")], None).await;
        insert_background_tool(&w.pool, "bg", 600, json!({"llm": true})).await;
        grant_both(&w.pool, &w.alice, "chan-1", "tool:bg").await;
        scope_the_parent(&w, &scope_a()).await;
        drive(&w, run_ctx(&w).await).await;
        let started = w.jobs.started();
        assert_eq!(started.len(), 1, "{started:?}");
        scoped_of(&started[0].inv.scope, w.parent.id.0, &scope_a());
        let token = started[0]
            .delegation
            .clone()
            .expect("a `uses` tool gets a delegation");
        scoped_of(&delegation_scope(&w, &token), w.parent.id.0, &scope_a());
    }

    #[tokio::test]
    async fn turn_delegation_is_scoped() {
        let w = world_for(
            vec![tool_call("c1", "echo__ping", json!({})), reply("done")],
            None,
        )
        .await;
        scope_the_parent(&w, &scope_a()).await;
        drive(&w, run_ctx(&w).await).await;
        let tokens: Vec<String> = w.cap.delegations().into_iter().flatten().collect();
        assert!(
            !tokens.is_empty(),
            "the capability call carried a delegation"
        );
        for token in &tokens {
            scoped_of(&delegation_scope(&w, token), w.parent.id.0, &scope_a());
        }
    }

    #[tokio::test]
    async fn unscoped_runs_and_turns_mint_the_old_types() {
        // An unscoped run (scope_task names an unscoped task) and an ordinary turn: no scope anywhere.
        for as_run in [true, false] {
            let w = world_for(
                vec![
                    tool_call("c1", "plain", json!({})),
                    tool_call("c2", "echo__ping", json!({})),
                    reply("done"),
                ],
                None,
            )
            .await;
            let mut ctx = run_ctx(&w).await;
            if !as_run {
                ctx.kind = TurnKind::Inbound;
            }
            drive(&w, ctx).await;
            assert_eq!(w.jobs.scopes_for("plain"), vec![ScopeClaim::Unscoped]);
            let token = w
                .jobs
                .delegations_for("plain")
                .remove(0)
                .expect("delegation");
            assert_eq!(delegation_scope(&w, &token), ScopeClaim::Unscoped);
            let caps: Vec<String> = w.cap.delegations().into_iter().flatten().collect();
            assert!(!caps.is_empty());
            for token in caps {
                assert_eq!(delegation_scope(&w, &token), ScopeClaim::Unscoped);
            }
        }
    }

    /// Runs `ctx` with the model held at its first request, lets `sabotage` change the database, then lets the model answer.
    async fn drive_sabotaged(
        w: &W,
        ctx: TurnContext,
        sabotage: impl std::future::Future<Output = ()>,
    ) {
        let run = run_turn(&w.deps, ctx, Some("go".into()), Vec::new());
        let mut run = Box::pin(tokio::time::timeout(
            std::time::Duration::from_secs(60),
            run,
        ));
        tokio::select! {
            _ = &mut run => panic!("the turn ended while the model was held"),
            _ = w.gate.wait_entered(1) => {}
        }
        sabotage.await;
        w.gate.release();
        run.await
            .expect("the turn must not hang")
            .expect("the turn itself must not error");
    }

    /// The hook payloads the guard saw for calls of `tool`.
    fn guard_saw(w: &W, tool: &str) -> usize {
        w.cap
            .arguments()
            .into_iter()
            .filter(|(endpoint, a)| endpoint == GUARD_URL && a["tool"] == tool)
            .count()
    }

    #[tokio::test]
    async fn scope_lookup_failure_refuses_the_call_before_the_guards() {
        let _m = REFUSALS.lock().await;
        let w = world_held(
            vec![
                tool_call("c1", "plain", json!({})),
                tool_call("c2", "echo__ping", json!({})),
                reply("done"),
            ],
            None,
            1,
        )
        .await;
        scope_the_parent(&w, &scope_a()).await;
        // The scope becomes unreadable after the run started: a stored scope that does not parse (the trigger is off only to plant it).
        let pool = w.pool.clone();
        let parent = w.parent.id.0;
        let before = refused("lookup_failed");
        drive_sabotaged(&w, run_ctx(&w).await, async move {
            sqlx::query("ALTER TABLE task DISABLE TRIGGER task_target_scope_immutable").execute(&pool).await.unwrap();
            sqlx::query("UPDATE task SET target_scope = '{\"targets\": [{\"host\": \"not a host\"}]}'::jsonb WHERE id = $1")
                .bind(parent)
                .execute(&pool)
                .await
                .unwrap();
        })
        .await;
        let requests = w.llm.requests();
        assert_eq!(result_text(&requests[1], "c1"), LOOKUP_TEXT);
        assert_eq!(result_text(&requests[2], "c2"), LOOKUP_TEXT);
        assert!(w.jobs.scopes_for("plain").is_empty(), "no Job was run");
        assert_eq!(
            guard_saw(&w, "plain") + guard_saw(&w, "echo__ping"),
            0,
            "the guard never saw a refused call"
        );
        assert!(
            w.cap
                .calls()
                .iter()
                .all(|(_, _, tool)| tool.is_empty() || tool.starts_with("kubeclaw.")),
            "{:?}",
            w.cap.calls()
        );
        // Both calls count; the later guard phases of the run read the same unreadable scope and count too.
        assert!(refused("lookup_failed") - before >= 2.0);
    }

    #[tokio::test]
    async fn a_vanished_scope_task_refuses_the_call() {
        let _m = REFUSALS.lock().await;
        let w = world_held(
            vec![tool_call("c1", "plain", json!({})), reply("done")],
            None,
            1,
        )
        .await;
        // The context names a scope task of its own; its row is removed after the run started.
        let other = common::running_task(&w.pool, w.alice, "c1", "other-1")
            .await
            .id
            .0;
        let mut ctx = run_ctx(&w).await;
        ctx.kind = TurnKind::AgentRun {
            run: Uuid::new_v4(),
            user_present: false,
            depth: 0,
            nest: false,
            scope_task: Some(other),
            budget_root: None,
        };
        let pool = w.pool.clone();
        drive_sabotaged(&w, ctx, async move {
            sqlx::query("DELETE FROM task WHERE id = $1")
                .bind(other)
                .execute(&pool)
                .await
                .unwrap();
        })
        .await;
        assert!(w.jobs.scopes_for("plain").is_empty());
        assert_eq!(result_text(&w.llm.requests()[1], "c1"), LOOKUP_TEXT);
    }

    fn descriptor(n: u128, pad: usize) -> SvcDescriptor {
        SvcDescriptor {
            id: Uuid::from_u128(n),
            owner: None,
            host: format!("{}.example.com", "d".repeat(pad)),
            port: 443,
            path_prefix: String::new(),
            position: ServicePosition::Bearer,
            secret: SvcSecret::Managed {
                key: "shared-key".into(),
            },
            template: false,
        }
    }

    /// The broker's real over-the-ceiling error for a scoped broker token with sixteen long service descriptors.
    fn real_oversize_error(claim: &ScopeClaim) -> kubeclaw_broker::ScopedTokenTooLarge {
        let ring = kubeclaw_broker::KeyRing::generate("k1");
        let mint = |pad: usize| {
            let svc: Vec<SvcDescriptor> = (1..=16u128).map(|n| descriptor(n, pad)).collect();
            ring.mint_job_with_services(
                uuid::Uuid::from_u128(1),
                "u",
                &[],
                "",
                &svc,
                std::time::Duration::from_secs(60),
                claim,
            )
        };
        let mut pad = 1;
        loop {
            match mint(pad) {
                Ok(_) => pad += 20,
                Err(e) => {
                    return *e
                        .downcast_ref::<kubeclaw_broker::ScopedTokenTooLarge>()
                        .expect("a typed error")
                }
            }
            assert!(pad < 4000, "the ceiling was never reached");
        }
    }

    #[tokio::test]
    async fn a_mint_over_the_ceiling_refuses_the_call_never_downgrades() {
        let _m = REFUSALS.lock().await;
        let claim = ScopeClaim::Scoped {
            root: Uuid::new_v4(),
            scope: Arc::new(TargetScope::parse(&scope_a()).unwrap()),
        };
        let error = real_oversize_error(&claim);
        assert!(
            error.to_string().contains("scoped token too large"),
            "{error}"
        );
        let ok =
            JobResult::Ok(json!({"content": [{"type": "text", "text": "ok"}], "isError": false}));
        let jobs = Arc::new(
            FakeJobRunner::new(HashMap::from([("plain".to_string(), ok)]))
                .with_run_error("plain", move || {
                    anyhow::Error::new(error).context("minting the job token")
                }),
        );
        let w = world_for(
            vec![tool_call("c1", "plain", json!({})), reply("done")],
            Some(jobs),
        )
        .await;
        scope_the_parent(&w, &scope_a()).await;
        let before = refused("mint_oversize");
        drive(&w, run_ctx(&w).await).await;
        assert_eq!(result_text(&w.llm.requests()[1], "c1"), MINT_TEXT);
        assert_eq!(
            w.jobs.scopes_for("plain").len(),
            1,
            "exactly one attempt, with the scoped claim: never a retry unscoped"
        );
        assert_eq!(refused("mint_oversize") - before, 1.0);
    }

    #[tokio::test]
    async fn user_credentials_token_is_scoped() {
        use kubeclaw_coordinator::secrets::resolve::TurnOrigin;
        use kubeclaw_store::registry::{put_capability, CapabilityManifest};
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        let alice = common::insert_user(&pool, "alice").await;
        common::insert_channel(&pool, "chan-1").await;
        let tmpl = Uuid::new_v4();
        common::seed_service(
            &pool,
            &common::SeedService {
                id: tmpl,
                name: "github",
                owner: None,
                scope: "per_user",
                status: "active",
                shared_secret: None,
            },
        )
        .await;
        common::seed_user_secret(&pool, alice.0, &tmpl.to_string()).await;
        put_capability(
            &pool,
            &CapabilityManifest {
                upstream: None,
                tools: None,
                approval_tools: Vec::new(),
                parallel_tools: Vec::new(),
                name: "gh".into(),
                image: format!("registry.example/gh@sha256:{}", "0".repeat(64)),
                endpoint: "http://gh.test/mcp".into(),
                credentials: vec![],
                user_credentials: vec!["github".into()],
                hooks: vec![],
                hook_config: Default::default(),
                uses: Default::default(),
                identity_claims: None,
                workload: None,
                tool_timeouts: Default::default(),
            },
        )
        .await
        .unwrap();
        common::grant_both(&pool, &alice, "chan-1", "capability:gh").await;
        common::grant_both(&pool, &alice, "chan-1", "credential:github").await;
        let lookup = McpTool {
            name: "lookup".into(),
            description: "d".into(),
            input_schema: json!({"type": "object"}),
            title: None,
            output_schema: None,
            annotations: None,
        };
        let cap = Arc::new(FakeCapability::new(
            vec![lookup],
            HashMap::from([("lookup".to_string(), ok_result())]),
        ));
        let llm = Arc::new(kubeclaw_coordinator::llm::FakeLlm::scripted(vec![
            tool_call("c1", "gh__lookup", json!({})),
            common::done(),
        ]));
        let mut deps = common::rich_deps(
            pool.clone(),
            llm,
            cap.clone(),
            Arc::new(common::RecordingSink::default()),
        );
        deps.services = Arc::new(kubeclaw_coordinator::ServiceContext {
            broker_base_url: "http://broker.test:8443".into(),
            ..Default::default()
        });
        let task = common::running_task(&pool, alice, "thread-1", "t-1").await;
        sqlx::query("UPDATE task SET target_scope = $2, target_scope_root = id WHERE id = $1")
            .bind(task.id.0)
            .bind(canonical(&scope_a()))
            .execute(&pool)
            .await
            .unwrap();
        let mut ctx = common::turn_ctx(&pool, alice, "chan-1", "thread-1").await;
        ctx.origin = TurnOrigin::direct();
        ctx.kind = TurnKind::AgentRun {
            run: Uuid::new_v4(),
            user_present: false,
            depth: 0,
            nest: false,
            scope_task: Some(task.id.0),
            budget_root: None,
        };
        run_turn(&deps, ctx, Some("go".into()), Vec::new())
            .await
            .unwrap();
        let tokens: Vec<String> = cap
            .user_credential_tokens_for_tests()
            .into_iter()
            .filter_map(|(_, t)| t)
            .collect();
        assert_eq!(
            tokens.len(),
            1,
            "the call carried its user-credentials token"
        );
        let claims = deps
            .keyring
            .as_ref()
            .unwrap()
            .verify(&tokens[0])
            .expect("verifies");
        let tsc = claims
            .tsc
            .expect("a scoped call's user-credentials token is the scoped type");
        assert_eq!(tsc.root, task.id.0.to_string());
        assert_eq!(tsc.scope.canonical_json(), canonical(&scope_a()));
    }

    /// The delegations the guard was handed for hook `hook`, in call order.
    fn guard_delegations(w: &W, hook: &str) -> Vec<String> {
        w.cap
            .calls_with_delegation()
            .into_iter()
            .filter(|((endpoint, _, tool), _)| endpoint == GUARD_URL && tool == hook)
            .filter_map(|(_, d)| d)
            .collect()
    }

    #[tokio::test]
    async fn guard_delegations_are_scoped_in_the_call_and_result_phases() {
        let w = world_for(
            vec![tool_call("c1", "plain", json!({})), reply("done")],
            None,
        )
        .await;
        scope_the_parent(&w, &scope_a()).await;
        drive(&w, run_ctx(&w).await).await;
        // on_tool_call carries the claim read at admission; on_tool_result and on_turn_post look it up in `run_phase`.
        for hook in [
            "kubeclaw.on_tool_call",
            "kubeclaw.on_tool_result",
            "kubeclaw.on_turn_post",
        ] {
            let tokens = guard_delegations(&w, hook);
            assert!(
                !tokens.is_empty(),
                "{hook}: the guard was called with a delegation"
            );
            for token in &tokens {
                scoped_of(&delegation_scope(&w, token), w.parent.id.0, &scope_a());
            }
        }
    }

    #[tokio::test]
    async fn a_non_tool_call_phase_is_scoped_and_fails_closed() {
        use kubeclaw_coordinator::turn::hooks::{run_hooks, HookKind};
        let _m = REFUSALS.lock().await;
        let w = world_for(vec![], None).await;
        scope_the_parent(&w, &scope_a()).await;
        let ctx = run_ctx(&w).await;
        // A hook's delegation is tied to a live call of a live turn, so the turn is registered the way `run_turn` registers it.
        let _live = w
            .deps
            .live_turns
            .register(&ctx.turn_id.0, ctx.principal, 0, 1)
            .unwrap();
        let ran = run_hooks(&w.deps, &ctx, HookKind::OnTurnPost, json!({}))
            .await
            .expect("a readable scope runs the phase");
        assert!(!ran.is_empty(), "positive control: the guard was called");
        let calls = guard_delegations(&w, "kubeclaw.on_turn_post");
        assert_eq!(calls.len(), 1);
        scoped_of(&delegation_scope(&w, &calls[0]), w.parent.id.0, &scope_a());
        // The scope becomes unreadable: the phase errors and calls no guard.
        sqlx::query("ALTER TABLE task DISABLE TRIGGER task_target_scope_immutable")
            .execute(&w.pool)
            .await
            .unwrap();
        sqlx::query("UPDATE task SET target_scope = '{\"targets\": [{\"host\": \"not a host\"}]}'::jsonb WHERE id = $1")
            .bind(w.parent.id.0)
            .execute(&w.pool)
            .await
            .unwrap();
        let calls_before = w.cap.calls().len();
        let before = refused("lookup_failed");
        let failed = run_hooks(&w.deps, &ctx, HookKind::OnTurnPost, json!({})).await;
        assert!(
            failed.is_err(),
            "an unreadable scope ends the phase: {failed:?}"
        );
        assert_eq!(w.cap.calls().len(), calls_before, "no guard was called");
        assert_eq!(refused("lookup_failed") - before, 1.0);
    }

    #[tokio::test]
    async fn a_run_whose_task_vanishes_at_its_start_runs_nothing() {
        // `child` records a start in the process-global start counter, which other tests assert deltas of: hold the lock
        // (every test in this file that starts a run through `child` or the start handler must).
        let _m = super::METRICS.lock().await;
        let w = world_for(
            vec![tool_call("c1", "plain", json!({})), reply("done")],
            None,
        )
        .await;
        let run = child(&w, "scan").await;
        // The task row disappears between the claim and the scope resolution: the run keeps its task id (the foreign key is dropped for
        // the test) and a trigger deletes the task when the run is claimed.
        sqlx::query("ALTER TABLE agent_run DROP CONSTRAINT agent_run_task_id_fkey")
            .execute(&w.pool)
            .await
            .unwrap();
        sqlx::query(
            "CREATE FUNCTION drop_task_on_claim() RETURNS trigger AS $$ BEGIN DELETE FROM task WHERE id = NEW.task_id; RETURN NEW; END $$ LANGUAGE plpgsql",
        )
        .execute(&w.pool)
        .await
        .unwrap();
        sqlx::query("CREATE TRIGGER drop_task_on_claim AFTER UPDATE ON agent_run FOR EACH ROW WHEN (OLD.status = 'pending' AND NEW.status = 'running') EXECUTE FUNCTION drop_task_on_claim()")
            .execute(&w.pool)
            .await
            .unwrap();
        run_pending(&w).await;
        let (status, text): (String, String) =
            sqlx::query_as("SELECT status, result_preview FROM agent_run WHERE id = $1")
                .bind(run)
                .fetch_one(&w.pool)
                .await
                .unwrap();
        // A vanished task ends the run as stopped (the task is already over); the unit test in `task/agent.rs` pins the store-error
        // abort (`a_run_whose_scope_task_cannot_be_resolved_is_ended_not_continued`).
        assert_eq!(
            (status.as_str(), text.as_str()),
            ("cancelled", "the task ended before the run finished")
        );
        assert!(w.llm.requests().is_empty(), "no model call");
        assert!(w.jobs.scopes_for("plain").is_empty(), "no Job");
    }

    const PROFILE_TEXT: &str = "This tool needs network access outside the broker, which a task with a target scope may not have on this install; it was not started.";
    const SHARED_TEXT: &str = "This sandbox is shared with other work and cannot be used in a task with a target scope; it was not started.";
    const BOX_IMAGE: &str = "registry.example/box@sha256:0000000000000000000000000000000000000000000000000000000000000000";

    fn profiles(json: Value) -> Arc<kubeclaw_coordinator::egress::EgressProfiles> {
        Arc::new(kubeclaw_coordinator::egress::EgressProfiles::parse(&json.to_string()).unwrap())
    }

    /// The row `sandbox-<name>` answers `ok`, the registry tool `plain` too.
    fn sandbox_jobs(names: &[&str]) -> Arc<FakeJobRunner> {
        let answer =
            JobResult::Ok(json!({"content": [{"type": "text", "text": "ran"}], "isError": false}));
        let mut canned = HashMap::from([("plain".to_string(), answer.clone())]);
        for n in names {
            canned.insert(format!("sandbox-{n}"), answer.clone());
        }
        Arc::new(FakeJobRunner::new(canned))
    }

    /// A world offering `kubeclaw/sandbox_exec` and warm sandboxes, the model script `events`.
    async fn sandbox_world(
        events: Vec<Vec<kubeclaw_coordinator::llm::StreamEvent>>,
        jobs: Arc<FakeJobRunner>,
    ) -> W {
        sandbox_world_gated(events, jobs, None).await
    }

    /// [`sandbox_world`] with the per-task network policy gate set (`None`: the default, off).
    async fn sandbox_world_gated(
        events: Vec<Vec<kubeclaw_coordinator::llm::StreamEvent>>,
        jobs: Arc<FakeJobRunner>,
        gate: Option<bool>,
    ) -> W {
        world_opts(Opts {
            task_network_policies: gate.map(policies),
            events,
            jobs: Some(jobs),
            sandbox_exec: true,
            sandbox_warm: Some(kubeclaw_coordinator::turn::control::SandboxWarm {
                enabled: true,
                max_seconds: 3600,
                per_principal: 5,
                total: 50,
                task_max_seconds: 86400,
                task_per_principal: 4,
            }),
            ..Opts::default()
        })
        .await
    }

    /// Registers sandbox `name` (`network`, optional `warm` block), granted to alice, and binds an egress profile to `sandbox:<name>`.
    async fn put_sandbox(w: &W, name: &str, network: &str, warm: Option<Value>) {
        kubeclaw_store::sandbox::put(
            &w.pool,
            &kubeclaw_store::sandbox::SandboxManifest {
                name: name.into(),
                image: BOX_IMAGE.into(),
                description: format!("the {name} sandbox"),
                commands: json!({"mode": "any"}),
                network: network.into(),
                credentials: vec![],
                runtime_class: None,
                limits: json!({"timeout_seconds": 60, "cpu": "1", "memory": "512Mi", "output_max_bytes": 262_144, "work_mib": 256}),
                approval: "never".into(),
                warm,
                run_as: None,
                volumes: vec![],
                export: true,
            },
        )
        .await
        .unwrap();
        grant_both(&w.pool, &w.alice, "chan-1", &format!("sandbox:{name}")).await;
        if network == "profile" {
            w.jobs.set_egress_profiles(profiles(json!({"profiles": [{"name": "scan", "tools": [{"name": format!("sandbox:{name}"), "image": BOX_IMAGE}]}]})));
        }
    }

    fn exec_call(sandbox: &str) -> Vec<kubeclaw_coordinator::llm::StreamEvent> {
        tool_call(
            "c1",
            kubeclaw_coordinator::turn::sandbox::SANDBOX_EXEC_TOOL,
            json!({"sandbox": sandbox, "argv": ["/bin/echo", "x"]}),
        )
    }

    /// What one sandbox call of a run of the parent's engagement did.
    struct Seen {
        text: String,
        jobs: usize,
        profile_pod: f64,
        conversation_pod: f64,
        warm_starts: usize,
        warm_execs: usize,
    }

    /// Drives `exec_call(name)` in a run of the parent's engagement, scoped or not.
    async fn sandbox_call(name: &str, network: &str, warm: Option<Value>, scoped: bool) -> Seen {
        sandbox_call_bound(name, network, warm, scoped, true).await
    }

    /// [`sandbox_call`]; `bind` false leaves a profile sandbox without its egress binding (Unbound).
    async fn sandbox_call_bound(
        name: &str,
        network: &str,
        warm: Option<Value>,
        scoped: bool,
        bind: bool,
    ) -> Seen {
        sandbox_call_gated(name, network, warm, scoped, bind, None).await
    }

    /// [`sandbox_call_bound`] in a world whose per-task network policy gate is `gate`.
    async fn sandbox_call_gated(
        name: &str,
        network: &str,
        warm: Option<Value>,
        scoped: bool,
        bind: bool,
        gate: Option<bool>,
    ) -> Seen {
        let _m = REFUSALS.lock().await;
        let w = sandbox_world_gated(
            vec![exec_call(name), reply("done")],
            sandbox_jobs(&[name]),
            gate,
        )
        .await;
        put_sandbox(&w, name, network, warm).await;
        if !bind {
            w.jobs.set_egress_profiles(Default::default());
        }
        if scoped {
            scope_the_parent(&w, &scope_a()).await;
        }
        let (p, c) = (refused("profile_pod"), refused("conversation_pod"));
        drive(&w, run_ctx_with(&w, true).await).await;
        Seen {
            text: result_text(&w.llm.requests()[1], "c1"),
            jobs: w.jobs.scopes_for(&format!("sandbox-{name}")).len(),
            profile_pod: refused("profile_pod") - p,
            conversation_pod: refused("conversation_pod") - c,
            warm_starts: w.jobs.warm_starts(),
            warm_execs: w.jobs.warm_execs(),
        }
    }

    fn assert_refused(s: &Seen, text: &str, profile_pod: f64, conversation_pod: f64) {
        assert_eq!(s.text, text);
        assert_eq!(
            (s.jobs, s.warm_starts, s.warm_execs),
            (0, 0, 0),
            "nothing ran and no warm pod was started"
        );
        assert_eq!(
            (s.profile_pod, s.conversation_pod),
            (profile_pod, conversation_pod)
        );
    }

    fn conv_warm() -> Option<Value> {
        Some(json!({"idle_seconds": 900, "max_seconds": 3600}))
    }

    fn task_warm() -> Option<Value> {
        Some(json!({"idle_seconds": 900, "max_seconds": 3600, "scope": "task"}))
    }

    #[tokio::test]
    async fn a_per_call_profile_sandbox_is_refused_in_a_scoped_run() {
        assert_refused(
            &sandbox_call("sbprofcall", "profile", None, true).await,
            PROFILE_TEXT,
            1.0,
            0.0,
        );
        // control: the same call in an unscoped run is not touched
        let s = sandbox_call("sbprofcalluns", "profile", None, false).await;
        assert_eq!(
            (s.jobs, s.profile_pod, s.conversation_pod),
            (1, 0.0, 0.0),
            "{}",
            s.text
        );
    }

    #[tokio::test]
    async fn an_unbound_profile_sandbox_is_refused_in_a_scoped_run() {
        // Refused by the scope, not by the missing binding: the text and the metric are the scope's.
        assert_refused(
            &sandbox_call_bound("sbprofunbound", "profile", None, true, false).await,
            PROFILE_TEXT,
            1.0,
            0.0,
        );
    }

    #[tokio::test]
    async fn a_conversation_warm_profile_sandbox_is_refused_in_a_scoped_run() {
        assert_refused(
            &sandbox_call("sbprofconv", "profile", conv_warm(), true).await,
            SHARED_TEXT,
            0.0,
            1.0,
        );
        // control: unscoped, the same warm profile sandbox is used
        let s = sandbox_call("sbprofconvuns", "profile", conv_warm(), false).await;
        assert_eq!(
            (s.profile_pod, s.conversation_pod),
            (0.0, 0.0),
            "{}",
            s.text
        );
        assert!(
            s.warm_starts + s.warm_execs + s.jobs > 0,
            "the unscoped call reached a pod: {}",
            s.text
        );
    }

    #[tokio::test]
    async fn a_task_warm_profile_sandbox_is_refused_in_a_scoped_run() {
        assert_refused(
            &sandbox_call("sbproftask", "profile", task_warm(), true).await,
            PROFILE_TEXT,
            1.0,
            0.0,
        );
    }

    /// With the gate on, the turn layer lifts the profile refusal: a scoped registry tool with a profile reaches its Job on the run's claim.
    #[tokio::test]
    async fn gate_on_allows_a_scoped_registry_tool_with_a_profile() {
        let _m = REFUSALS.lock().await;
        let w = world_held_gated(
            vec![tool_call("c1", "plain", json!({})), reply("done")],
            None,
            0,
            Some(true),
        )
        .await;
        w.jobs.set_egress_profiles(profiles(json!({"profiles": [{"name": "scan", "tools": [{"name": "plain", "image": format!("registry.example/plain@sha256:{}", "0".repeat(64))}]}]})));
        scope_the_parent(&w, &scope_a()).await;
        let before = refused("profile_pod");
        drive(&w, run_ctx(&w).await).await;
        let seen = w.jobs.scopes_for("plain");
        assert_eq!(seen.len(), 1, "{}", result_text(&w.llm.requests()[1], "c1"));
        scoped_of(&seen[0], w.parent.id.0, &scope_a());
        assert_eq!(refused("profile_pod") - before, 0.0);
    }

    #[tokio::test]
    async fn gate_on_allows_a_scoped_per_call_profile_sandbox() {
        let s = sandbox_call_gated("sbprofcallon", "profile", None, true, true, Some(true)).await;
        assert_eq!(
            (s.jobs, s.profile_pod, s.conversation_pod),
            (1, 0.0, 0.0),
            "{}",
            s.text
        );
    }

    /// A task-scoped warm profile sandbox starts its pod on the run's claim; the pod's root is the claim's, not the task row's own id.
    #[tokio::test]
    async fn gate_on_allows_a_task_scoped_warm_profile_sandbox_and_the_pod_carries_the_root() {
        let _m = REFUSALS.lock().await;
        let name = "sbproftaskon";
        let w = sandbox_world_gated(
            vec![exec_call(name), reply("done")],
            sandbox_jobs(&[name]),
            Some(true),
        )
        .await;
        put_sandbox(&w, name, "profile", task_warm()).await;
        scope_the_parent(&w, &scope_a()).await;
        let root = w.parent.id.0;
        // A copy of the root's task row (a capability task started under the scoped run): its own id, the root's scope and root.
        let copy = copy_task(&w, "copy-1").await;
        assert_eq!(
            kubeclaw_store::task::target_scope_of(&w.pool, copy.id)
                .await
                .unwrap()
                .map(|(r, _)| r),
            Some(root),
            "the copy inherited the root's scope"
        );
        let mut ctx = run_ctx_with(&w, true).await;
        if let TurnKind::AgentRun { scope_task, .. } = &mut ctx.kind {
            *scope_task = Some(copy.id.0);
        }
        let before = refused("profile_pod");
        drive(&w, ctx).await;
        let pods = w.jobs.warm_pod_names();
        assert_eq!(pods.len(), 1, "{}", result_text(&w.llm.requests()[1], "c1"));
        scoped_of(
            &w.jobs.warm_pod_spec(&pods[0]).unwrap().scope,
            root,
            &scope_a(),
        );
        assert_ne!(
            root, copy.id.0,
            "the pod carries the root's id, not the copy's"
        );
        assert_eq!(refused("profile_pod") - before, 0.0);
    }

    /// A pod started under the gate is not served once the gate is off: a second deployment over the same database and runner (the gate
    /// switched off by a restart) refuses the call at admission, before the warm row is looked up, and touches neither pod nor row.
    #[tokio::test]
    async fn an_existing_warm_pod_is_refused_after_the_gate_is_switched_off() {
        let _m = REFUSALS.lock().await;
        let name = "sbprofgateflip";
        let w = sandbox_world_gated(
            vec![
                exec_call(name),
                reply("done"),
                tool_call(
                    "c2",
                    kubeclaw_coordinator::turn::sandbox::SANDBOX_EXEC_TOOL,
                    json!({"sandbox": name, "argv": ["/bin/echo", "x"]}),
                ),
                reply("done"),
            ],
            sandbox_jobs(&[name]),
            Some(true),
        )
        .await;
        put_sandbox(&w, name, "profile", task_warm()).await;
        scope_the_parent(&w, &scope_a()).await;
        drive(&w, run_ctx_with(&w, true).await).await;
        assert_eq!(
            w.jobs.warm_pod_names().len(),
            1,
            "{}",
            result_text(&w.llm.requests()[1], "c1")
        );
        let rows = |w: &W| {
            let pool = w.pool.clone();
            async move {
                sqlx::query_as::<_, (String,)>("SELECT state FROM warm_sandbox WHERE sandbox = $1")
                    .bind("sbprofgateflip")
                    .fetch_all(&pool)
                    .await
                    .unwrap()
            }
        };
        let rows_before = rows(&w).await;
        assert_eq!(rows_before.len(), 1);
        // The same deployment with the gate off: same database, runner, model, capability client and background state.
        let mut off = common::rich_deps(
            w.pool.clone(),
            w.deps.llm.clone(),
            w.deps.capabilities.clone(),
            w.deps.outbound.clone(),
        );
        off.jobs = w.jobs.clone();
        off.background = w.deps.background.clone();
        off.turn_control = Arc::new(
            kubeclaw_coordinator::turn::control::TurnControl::new(std::time::Duration::from_secs(
                60,
            ))
            .with_sandbox_exec(true)
            .with_sandbox_warm(kubeclaw_coordinator::turn::control::SandboxWarm {
                enabled: true,
                max_seconds: 3600,
                per_principal: 5,
                total: 50,
                task_max_seconds: 86400,
                task_per_principal: 4,
            })
            .with_task_network_policies(policies(false)),
        );
        let execs = w.jobs.warm_execs();
        let before = refused("profile_pod");
        let ctx = run_ctx_with(&w, true).await;
        run_turn(&off, ctx, Some("go".into()), Vec::new())
            .await
            .expect("the turn itself must not error");
        assert_eq!(result_text(&w.llm.requests()[3], "c2"), PROFILE_TEXT);
        assert_eq!(refused("profile_pod") - before, 1.0);
        assert_eq!(w.jobs.warm_execs(), execs, "the existing pod ran nothing");
        assert_eq!(w.jobs.warm_deletes(), 0, "the pod was not deleted");
        assert_eq!(
            w.jobs.warm_pod_names().len(),
            1,
            "and no second one started"
        );
        assert_eq!(rows(&w).await, rows_before, "the row is untouched");
    }

    /// A conversation-scoped warm profile sandbox is shared with other work: refused whichever way the gate is set.
    #[tokio::test]
    async fn gate_on_still_refuses_a_conversation_warm_profile_sandbox_with_the_shared_text() {
        assert_refused(
            &sandbox_call_gated(
                "sbprofconvon",
                "profile",
                conv_warm(),
                true,
                true,
                Some(true),
            )
            .await,
            SHARED_TEXT,
            0.0,
            1.0,
        );
    }

    #[tokio::test]
    async fn gate_off_explicit_still_refuses_a_conversation_warm_profile_sandbox_with_the_shared_text(
    ) {
        assert_refused(
            &sandbox_call_gated(
                "sbprofconvoff",
                "profile",
                conv_warm(),
                true,
                true,
                Some(false),
            )
            .await,
            SHARED_TEXT,
            0.0,
            1.0,
        );
    }

    /// With the gate set explicitly off, a profile pod is refused exactly as before (a per-call and a task-scoped warm one).
    #[tokio::test]
    async fn gate_set_off_refuses_a_profile_pod() {
        assert_refused(
            &sandbox_call_gated("sbprofcalloff", "profile", None, true, true, Some(false)).await,
            PROFILE_TEXT,
            1.0,
            0.0,
        );
        assert_refused(
            &sandbox_call_gated(
                "sbproftaskoff",
                "profile",
                task_warm(),
                true,
                true,
                Some(false),
            )
            .await,
            PROFILE_TEXT,
            1.0,
            0.0,
        );
    }

    /// With the gate on, a warm start whose task policy cannot be applied leaves no pod and says so with the fixed text.
    #[tokio::test]
    async fn gate_on_a_warm_start_policy_failure_starts_no_pod() {
        let _m = REFUSALS.lock().await;
        let name = "sbproftaskfail";
        let w = sandbox_world_gated(
            vec![exec_call(name), reply("done")],
            sandbox_jobs(&[name]),
            Some(true),
        )
        .await;
        put_sandbox(&w, name, "profile", task_warm()).await;
        scope_the_parent(&w, &scope_a()).await;
        w.jobs.set_warm_start_policy_failed(true);
        let before = refused("policy_failed");
        drive(&w, run_ctx_with(&w, true).await).await;
        assert_eq!(
            result_text(&w.llm.requests()[1], "c1"),
            "The task's network rules could not be applied, so the tool was not started."
        );
        assert!(w.jobs.warm_pod_names().is_empty(), "no pod");
        assert_eq!(refused("policy_failed") - before, 1.0);
    }

    #[tokio::test]
    async fn an_unscoped_run_is_unchanged_with_the_gate_on() {
        let s = sandbox_call_gated("sbprofunson", "profile", None, false, true, Some(true)).await;
        assert_eq!(
            (s.jobs, s.profile_pod, s.conversation_pod),
            (1, 0.0, 0.0),
            "{}",
            s.text
        );
        let s = sandbox_call_gated(
            "sbprofconvunson",
            "profile",
            conv_warm(),
            false,
            true,
            Some(true),
        )
        .await;
        assert!(s.warm_starts + s.warm_execs + s.jobs > 0, "{}", s.text);
    }

    /// A task-warm pod is bound to the claim it was started under: a pod started for an unscoped call (no task policy) never serves a
    /// scoped call of the same task, and the scoped call's pod is not reused by an unscoped one.
    #[tokio::test]
    async fn a_scoped_call_never_runs_in_a_warm_pod_started_under_another_claim() {
        let _m = REFUSALS.lock().await;
        let name = "sbtaskclaim";
        let w = sandbox_world_gated(
            vec![
                exec_call(name),
                reply("done"),
                exec_call(name),
                reply("done"),
                exec_call(name),
                reply("done"),
            ],
            sandbox_jobs(&[name]),
            Some(true),
        )
        .await;
        put_sandbox(&w, name, "profile", task_warm()).await;
        // First call: the task has no scope yet.
        drive(&w, run_ctx_with(&w, true).await).await;
        let first = w.jobs.warm_pod_names();
        assert_eq!(
            first.len(),
            1,
            "{}",
            result_text(&w.llm.requests()[1], "c1")
        );
        assert!(matches!(
            w.jobs.warm_pod_spec(&first[0]).unwrap().scope,
            ScopeClaim::Unscoped
        ));
        // The task gets its scope; the same task's next call must not be served by the unscoped pod.
        scope_the_parent(&w, &scope_a()).await;
        drive(&w, run_ctx_with(&w, true).await).await;
        let execs: Vec<String> = w
            .jobs
            .warm_exec_log()
            .into_iter()
            .map(|(p, _)| p)
            .collect::<Vec<_>>();
        assert_eq!(execs.len(), 2, "two calls ran");
        assert_ne!(execs[0], execs[1], "the scoped call ran in a new pod");
        let second = &execs[1];
        scoped_of(
            &w.jobs.warm_pod_spec(second).unwrap().scope,
            w.parent.id.0,
            &scope_a(),
        );
        // The same claim again reuses its pod.
        drive(&w, run_ctx_with(&w, true).await).await;
        let execs = w
            .jobs
            .warm_exec_log()
            .into_iter()
            .map(|(p, _)| p)
            .collect::<Vec<_>>();
        assert_eq!(execs.len(), 3);
        assert_eq!(&execs[2], second, "the same claim reuses its pod");
    }

    /// A broker pod holds no claim-bound credential and its egress ignores the claim: a conversation-warm broker sandbox is reused across
    /// an unscoped and a scoped call, with no restart.
    #[tokio::test]
    async fn a_broker_conversation_warm_pod_is_reused_across_unscoped_and_scoped_calls() {
        let _m = REFUSALS.lock().await;
        let name = "sbbrokerreuse";
        let w = sandbox_world_gated(
            vec![
                exec_call(name),
                reply("done"),
                exec_call(name),
                reply("done"),
                exec_call(name),
                reply("done"),
            ],
            sandbox_jobs(&[name]),
            Some(true),
        )
        .await;
        put_sandbox(&w, name, "broker", conv_warm()).await;
        drive(&w, run_ctx_with(&w, true).await).await;
        scope_the_parent(&w, &scope_a()).await;
        drive(&w, run_ctx_with(&w, true).await).await;
        drive(&w, run_ctx_with(&w, true).await).await;
        let pods: std::collections::BTreeSet<String> =
            w.jobs.warm_exec_log().into_iter().map(|(p, _)| p).collect();
        assert_eq!(
            w.jobs.warm_exec_log().len(),
            3,
            "{}",
            result_text(&w.llm.requests()[5], "c1")
        );
        assert_eq!(pods.len(), 1, "one pod served all three calls");
        assert_eq!(
            (w.jobs.warm_starts(), w.jobs.warm_deletes()),
            (1, 0),
            "no restart"
        );
    }

    /// The admission pre-approval peek compares against the row's scoped fingerprint: a `first_use` command already approved on a scoped
    /// task-warm profile row is found (no prompt, one audit row).
    #[tokio::test]
    async fn a_first_use_pre_approval_on_a_scoped_task_warm_profile_row_is_found() {
        let _m = REFUSALS.lock().await;
        let name = "sbfirstuse";
        let w = sandbox_world_gated(
            vec![
                exec_call(name),
                reply("done"),
                exec_call(name),
                reply("done"),
            ],
            sandbox_jobs(&[name]),
            Some(true),
        )
        .await;
        put_sandbox(&w, name, "profile", task_warm()).await;
        scope_the_parent(&w, &scope_a()).await;
        drive(&w, run_ctx_with(&w, true).await).await;
        let (row, fp): (Uuid, String) = sqlx::query_as(
            "SELECT id, fingerprint FROM warm_sandbox WHERE sandbox = $1 AND state <> 'stopping'",
        )
        .bind(name)
        .fetch_one(&w.pool)
        .await
        .unwrap();
        let entry_fp = |m: &kubeclaw_store::sandbox::SandboxManifest| {
            kubeclaw_coordinator::turn::sandbox::SandboxEntry::from_manifest(m)
                .unwrap()
                .with_warm_switch(true)
                .fingerprint()
        };
        let mut m = kubeclaw_store::sandbox::get(&w.pool, name)
            .await
            .unwrap()
            .unwrap();
        let suffix = fp
            .strip_prefix(entry_fp(&m).as_str())
            .expect("the row carries the sandbox fingerprint")
            .to_string();
        assert!(
            suffix.starts_with("|egress:") && suffix.contains("|scope:"),
            "{fp}"
        );
        // The sandbox becomes `first_use`; the live row follows (same pod) and has the command approved.
        m.approval = "first_use".into();
        m.commands = json!({"mode": "allowlist", "allow": ["/bin/echo"]});
        kubeclaw_store::sandbox::put(&w.pool, &m).await.unwrap();
        sqlx::query("UPDATE warm_sandbox SET fingerprint = $2, approved_commands = ARRAY['/bin/echo'] WHERE id = $1")
            .bind(row)
            .bind(format!("{}{suffix}", entry_fp(&m)))
            .execute(&w.pool)
            .await
            .unwrap();
        drive(&w, run_ctx_with(&w, true).await).await;
        assert_eq!(
            result_text(&w.llm.requests()[3], "c1"),
            "/bin/echo x",
            "the command ran in the row without a prompt"
        );
        assert_eq!(w.jobs.warm_starts(), 1, "the row was reused");
        let audited: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE reason = 'sandbox.first_use_preapproved' AND resource = $1")
            .bind(format!("sandbox:{name}"))
            .fetch_one(&w.pool)
            .await
            .unwrap();
        assert_eq!(audited, 1);
    }

    #[tokio::test]
    async fn a_broker_conversation_warm_sandbox_still_runs_in_a_scoped_run() {
        let s = sandbox_call("sbbrokerwarm", "broker", conv_warm(), true).await;
        assert_eq!(
            (s.profile_pod, s.conversation_pod),
            (0.0, 0.0),
            "{}",
            s.text
        );
        assert!(
            s.warm_starts + s.warm_execs + s.jobs > 0,
            "the call reached its pod: {}",
            s.text
        );
    }

    /// A task-scoped warm sandbox of a scoped run starts its pod on the run's claim (root and scope), and an unscoped run's on none.
    #[tokio::test]
    async fn a_task_warm_pod_of_a_scoped_run_starts_on_the_runs_claim() {
        let _m = REFUSALS.lock().await;
        for scoped in [true, false] {
            let name = if scoped { "sbtaskwarms" } else { "sbtaskwarmu" };
            let w =
                sandbox_world(vec![exec_call(name), reply("done")], sandbox_jobs(&[name])).await;
            put_sandbox(&w, name, "broker", task_warm()).await;
            if scoped {
                scope_the_parent(&w, &scope_a()).await;
            }
            drive(&w, run_ctx_with(&w, true).await).await;
            let pods = w.jobs.warm_pod_names();
            assert_eq!(
                pods.len(),
                1,
                "scoped={scoped}: {}",
                result_text(&w.llm.requests()[1], "c1")
            );
            let spec = w.jobs.warm_pod_spec(&pods[0]).unwrap();
            if scoped {
                scoped_of(&spec.scope, w.parent.id.0, &scope_a());
            } else {
                assert!(matches!(spec.scope, ScopeClaim::Unscoped));
            }
        }
    }

    #[tokio::test]
    async fn per_call_sandbox_without_a_profile_runs_scoped() {
        let s = sandbox_call("sbbrokercall", "broker", None, true).await;
        assert_eq!((s.jobs, s.profile_pod), (1, 0.0), "{}", s.text);
        let _m = REFUSALS.lock().await;
        let w = sandbox_world(
            vec![exec_call("sbbrokertok"), reply("done")],
            sandbox_jobs(&["sbbrokertok"]),
        )
        .await;
        put_sandbox(&w, "sbbrokertok", "broker", None).await;
        scope_the_parent(&w, &scope_a()).await;
        drive(&w, run_ctx_with(&w, true).await).await;
        let seen = w.jobs.scopes_for("sandbox-sbbrokertok");
        assert_eq!(seen.len(), 1);
        scoped_of(&seen[0], w.parent.id.0, &scope_a());
    }

    #[tokio::test]
    async fn profile_registry_tool_is_refused_in_a_scoped_run_and_allowed_unscoped() {
        let _m = REFUSALS.lock().await;
        let bind = |w: &W| {
            w.jobs.set_egress_profiles(profiles(json!({"profiles": [{"name": "scan", "tools": [{"name": "plain", "image": format!("registry.example/plain@sha256:{}", "0".repeat(64))}]}]})));
        };
        let w = world_for(
            vec![tool_call("c1", "plain", json!({})), reply("done")],
            None,
        )
        .await;
        bind(&w);
        scope_the_parent(&w, &scope_a()).await;
        let before = refused("profile_pod");
        drive(&w, run_ctx(&w).await).await;
        assert_eq!(result_text(&w.llm.requests()[1], "c1"), PROFILE_TEXT);
        assert!(w.jobs.scopes_for("plain").is_empty(), "no Job");
        assert_eq!(
            guard_saw(&w, "plain"),
            1,
            "the guard saw the call once; the refusal follows the guards"
        );
        assert_eq!(refused("profile_pod") - before, 1.0);
        // unscoped control
        let w = world_for(
            vec![tool_call("c1", "plain", json!({})), reply("done")],
            None,
        )
        .await;
        bind(&w);
        let before = refused("profile_pod");
        drive(&w, run_ctx(&w).await).await;
        assert_eq!(
            w.jobs.scopes_for("plain").len(),
            1,
            "an unscoped call to a profile tool runs"
        );
        assert_eq!(refused("profile_pod") - before, 0.0);
    }

    #[tokio::test]
    async fn guard_payload_names_the_scope_in_a_scoped_run_and_not_otherwise() {
        let w = world_for(
            vec![tool_call("c1", "plain", json!({})), reply("done")],
            None,
        )
        .await;
        scope_the_parent(&w, &scope_a()).await;
        drive(&w, run_ctx(&w).await).await;
        let sent: Vec<Value> = w
            .cap
            .arguments()
            .into_iter()
            .filter(|(e, a)| e == GUARD_URL && a["tool"] == "plain" && a.get("is_error").is_none())
            .map(|(_, a)| a)
            .collect();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["task_id"], json!(w.parent.id.0.to_string()));
        assert_eq!(sent[0]["target_scope"], canonical(&scope_a()));
        kubeclaw_proto::validate(kubeclaw_proto::SchemaKind::HookOnToolCallArgs, &sent[0]).unwrap();
        let w = world_for(
            vec![tool_call("c1", "plain", json!({})), reply("done")],
            None,
        )
        .await;
        drive(&w, run_ctx(&w).await).await;
        let sent: Vec<Value> = w
            .cap
            .arguments()
            .into_iter()
            .filter(|(e, a)| e == GUARD_URL && a["tool"] == "plain" && a.get("is_error").is_none())
            .map(|(_, a)| a)
            .collect();
        assert_eq!(sent.len(), 1);
        assert!(
            sent[0].get("task_id").is_none() && sent[0].get("target_scope").is_none(),
            "{}",
            sent[0]
        );
    }
}

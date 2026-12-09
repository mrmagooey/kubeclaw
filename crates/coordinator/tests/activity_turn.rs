//! Task 3 of the v2 activity view (docs/specs/2026-11-27-v2-activity.md 4.2, 4.5, 5): the main turn loop publishes its events to the
//! hub of `TurnControl`. In-process, no HTTP except the admin cancel route: a real `run_turn` over Postgres with `FakeLlm`,
//! `FakeCapability` and `FakeJobRunner`, read back through `ActivityHub::visible_summaries` / `turn_view` with an owner `Reader`.
//! alice on `chan-1` holds the capability `echo` (tools `a`, `b`, `c`), so every turn of these tests has an entry she owns.

mod common;

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use common::approvals_world as aw;
use common::{
    done, grant_both, insert_channel, insert_tool, insert_user, rich_deps, seed_capability,
    turn_ctx, RecordingSink,
};
use kubeclaw_coordinator::activity::event::{project, EventBody, Outcome, RefusedBy};
use kubeclaw_coordinator::activity::{access::Level, access::Reader, ActivityHub, TurnView};
use kubeclaw_coordinator::fake_sync::{Gate, Rendezvous};
use kubeclaw_coordinator::jobs::JobResult;
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::turn::control::TurnControl;
use kubeclaw_coordinator::{
    run_turn, CallResult, FakeCapability, FakeJobRunner, McpTool, RouteOutcome, TurnDeps,
};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;

const CHAN: &str = "chan-1";
const ECHO: &str = "http://echo.test/mcp";
const CALLH: &str = "kubeclaw.on_tool_call";
const PRE: &str = "kubeclaw.on_turn_pre";
const HANG: Duration = Duration::from_secs(30);

fn call(id: &str, name: &str, args: Value) -> StreamEvent {
    StreamEvent::ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: args,
    }
}

fn batch(calls: Vec<StreamEvent>) -> Vec<StreamEvent> {
    let mut v = calls;
    v.push(StreamEvent::End {
        stop_reason: "tool_use".into(),
    });
    v
}

fn text_result(text: &str) -> CallResult {
    CallResult {
        content: json!([{"type": "text", "text": text}]),
        is_error: false, structured_content: None,
    }
}

fn echo_cap(names: &[&str]) -> FakeCapability {
    FakeCapability::new(
        names
            .iter()
            .map(|n| McpTool {
                name: (*n).into(),
                description: "d".into(),
                input_schema: json!({"type": "object"}), title: None, output_schema: None, annotations: None,
            })
            .collect(),
        names
            .iter()
            .map(|n| (n.to_string(), text_result(&format!("{n}-out"))))
            .collect(),
    )
}

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    alice: PrincipalId,
    deps: Arc<TurnDeps>,
}

async fn world(script: Vec<Vec<StreamEvent>>, cap: FakeCapability) -> W {
    world_with(script, cap, |_, _| {}).await
}

async fn world_with(
    script: Vec<Vec<StreamEvent>>,
    cap: FakeCapability,
    tweak: impl FnOnce(&mut TurnDeps, &PgPool),
) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await;
    insert_channel(&pool, CHAN).await;
    seed_capability(&pool, "echo", ECHO, &[]).await;
    grant_both(&pool, &alice, CHAN, "capability:echo").await;
    insert_tool(&pool, "r1").await;
    grant_both(&pool, &alice, CHAN, "tool:r1").await;
    let llm = Arc::new(FakeLlm::scripted(script));
    let mut d = rich_deps(
        pool.clone(),
        llm,
        Arc::new(cap),
        Arc::new(RecordingSink::default()),
    );
    d.jobs = Arc::new(FakeJobRunner::new(Default::default()));
    tweak(&mut d, &pool);
    W {
        pool,
        _g: g,
        alice,
        deps: Arc::new(d),
    }
}

fn hub(w: &W) -> &Arc<ActivityHub> {
    w.deps.turn_control.activity()
}

fn owner(p: PrincipalId) -> Reader {
    Reader {
        principal: p,
        admin: false,
        members: HashSet::new(),
    }
}

/// One turn in conversation `c1`, bounded so a broken schedule fails instead of hanging. Returns the turn id.
async fn run(w: &W) -> (String, anyhow::Result<RouteOutcome>) {
    let ctx = turn_ctx(&w.pool, w.alice, CHAN, "c1").await;
    let id = ctx.turn_id.0.clone();
    let r = tokio::time::timeout(HANG, run_turn(&w.deps, ctx, Some("go".into()), Vec::new()))
        .await
        .expect("the turn hung");
    (id, r)
}

fn view(w: &W, turn: &str) -> TurnView {
    hub(w)
        .turn_view(&owner(w.alice), turn)
        .expect("the owner sees the entry")
}

fn kinds(v: &TurnView) -> Vec<&'static str> {
    v.events.iter().map(|e| e.body.kind()).collect()
}

fn finished_of<'a>(v: &'a TurnView, id: &str) -> Vec<&'a EventBody> {
    v.events
        .iter()
        .map(|e| &e.body)
        .filter(|b| matches!(b, EventBody::ToolFinished { call_id, .. } if call_id == id))
        .collect()
}

fn started_of<'a>(v: &'a TurnView, id: &str) -> Vec<&'a EventBody> {
    v.events
        .iter()
        .map(|e| &e.body)
        .filter(|b| matches!(b, EventBody::ToolStarted { call_id, .. } if call_id == id))
        .collect()
}

fn outcome(v: &TurnView) -> Outcome {
    v.events
        .iter()
        .rev()
        .find_map(|e| match &e.body {
            EventBody::TurnEnded { outcome, .. } => Some(*outcome),
            _ => None,
        })
        .expect("turn.ended is published")
}

/// The one `tool.finished` of `id`: `(ok, code, refused_by)`.
fn finish_facts(v: &TurnView, id: &str) -> (bool, Option<String>, Option<RefusedBy>) {
    let f = finished_of(v, id);
    assert_eq!(
        f.len(),
        1,
        "exactly one tool.finished for {id}: {:?}",
        kinds(v)
    );
    match f[0] {
        EventBody::ToolFinished {
            ok,
            code,
            refused_by,
            ..
        } => (*ok, code.clone(), *refused_by),
        _ => unreachable!(),
    }
}

fn usage(i: u32, o: u32) -> StreamEvent {
    StreamEvent::usage(i, Some(o))
}

async fn seed_guard(w: &W, name: &str, hook: &str) {
    seed_capability(&w.pool, name, &format!("http://{name}.test/mcp"), &[hook]).await;
    sqlx::query("UPDATE capability_manifest SET hook_config = $2 WHERE name = $1")
        .bind(name)
        .bind(json!({ hook: {} }))
        .execute(&w.pool)
        .await
        .unwrap();
    grant_both(&w.pool, &w.alice, CHAN, &format!("capability:{name}")).await;
}

fn deny_meta() -> Option<Value> {
    Some(json!({"kubeclaw/verdict": "deny"}))
}

#[tokio::test]
async fn turn_with_a_tool_call_publishes_the_full_sequence() {
    let script = vec![
        {
            let mut v = vec![usage(100, 20)];
            v.extend(batch(vec![call("c1", "echo__a", json!({"x": 1}))]));
            v
        },
        vec![
            usage(150, 30),
            StreamEvent::TextDelta("done".into()),
            StreamEvent::End {
                stop_reason: "end_turn".into(),
            },
        ],
    ];
    let w = world(script, echo_cap(&["a"])).await;
    let (id, r) = run(&w).await;
    r.unwrap();
    let v = view(&w, &id);
    assert_eq!(
        kinds(&v),
        [
            "turn.started",
            "model.started",
            "model.finished",
            "tool.started",
            "tool.finished",
            "model.started",
            "model.finished",
            "turn.ended"
        ]
    );
    let calls: Vec<u32> = v
        .events
        .iter()
        .filter_map(|e| {
            if let EventBody::ModelStarted { model_call, .. } = e.body {
                Some(model_call)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(calls, [1, 2]);
    match &v.events[2].body {
        EventBody::ModelFinished {
            model_call,
            input_tokens,
            output_tokens,
            stop_reason,
        } => {
            assert_eq!(
                (
                    *model_call,
                    *input_tokens,
                    *output_tokens,
                    stop_reason.as_deref()
                ),
                (1, Some(100), Some(20), Some("tool_use"))
            );
        }
        other => panic!("{other:?}"),
    }
    match &v.events[3].body {
        EventBody::ToolStarted {
            call_id,
            call_index,
            tool,
            ..
        } => assert_eq!(
            (call_id.as_str(), *call_index, tool.as_str()),
            ("c1", Some(1), "echo__a")
        ),
        other => panic!("{other:?}"),
    }
    assert_eq!(finish_facts(&v, "c1"), (true, None, None));
    assert_eq!(outcome(&v), Outcome::Completed);
    assert_eq!(
        (
            v.summary.model_calls,
            v.summary.input_tokens,
            v.summary.output_tokens,
            v.summary.open_tools
        ),
        (2, 250, 50, 0)
    );
    assert!(v.summary.ended);
}

#[tokio::test]
async fn call_index_continues_across_batches() {
    let script = vec![
        batch(vec![
            call("c1", "echo__a", json!({})),
            call("c2", "echo__b", json!({})),
        ]),
        batch(vec![call("c3", "echo__a", json!({}))]),
        done(),
    ];
    let w = world(script, echo_cap(&["a", "b"])).await;
    let (id, r) = run(&w).await;
    r.unwrap();
    let v = view(&w, &id);
    let idx: Vec<(String, Option<u32>)> = v
        .events
        .iter()
        .filter_map(|e| {
            if let EventBody::ToolStarted {
                call_id,
                call_index,
                ..
            } = &e.body
            {
                Some((call_id.clone(), *call_index))
            } else {
                None
            }
        })
        .collect();
    assert_eq!(
        idx,
        [
            ("c1".to_string(), Some(1)),
            ("c2".to_string(), Some(2)),
            ("c3".to_string(), Some(3))
        ]
    );
}

#[tokio::test]
async fn entry_opens_after_registration_only() {
    let w = world(vec![done()], echo_cap(&[])).await;
    let ctx = turn_ctx(&w.pool, w.alice, CHAN, "c1").await;
    // The id is already live: the turn is refused before it registers, so it opens no entry.
    let _live = w
        .deps
        .live_turns
        .register(&ctx.turn_id.0, w.alice, 0, 1)
        .expect("not yet live");
    let _ = tokio::time::timeout(HANG, run_turn(&w.deps, ctx, Some("go".into()), Vec::new()))
        .await
        .expect("no hang");
    assert!(hub(&w)
        .visible_summaries(&owner(w.alice), None, None)
        .is_empty());
}

#[tokio::test]
async fn refused_call_has_finished_only() {
    // A guard's deny on `on_tool_call`.
    let cap = echo_cap(&["a"]).with_endpoint_answer(
        "http://gd.test/mcp",
        CALLH,
        text_result(""),
        deny_meta(),
    );
    let w = world(
        vec![batch(vec![call("c1", "echo__a", json!({}))]), done()],
        cap,
    )
    .await;
    seed_guard(&w, "gd", CALLH).await;
    let (id, r) = run(&w).await;
    r.unwrap();
    let v = view(&w, &id);
    assert!(
        started_of(&v, "c1").is_empty(),
        "a refused call has no tool.started"
    );
    assert_eq!(
        finish_facts(&v, "c1"),
        (false, Some("not_permitted".into()), Some(RefusedBy::Guard))
    );
    assert_eq!(v.summary.open_tools, 0);

    // A grant revoked after the listing: the re-authorization refuses.
    let w = world_with(
        vec![batch(vec![call("c1", "echo__a", json!({}))]), done()],
        echo_cap(&["a"]),
        |d, pool| {
            d.policy = Arc::new(DenyOnRecheck {
                inner: kubeclaw_policy::SqlPolicyEngine::new(pool.clone()),
                resource: "capability:echo/a",
            });
        },
    )
    .await;
    let (id, r) = run(&w).await;
    r.unwrap();
    let v = view(&w, &id);
    assert!(started_of(&v, "c1").is_empty());
    assert_eq!(
        finish_facts(&v, "c1"),
        (false, Some("not_permitted".into()), Some(RefusedBy::Policy))
    );
}

/// Denies one resource at the call's re-authorization (the listing never authorizes a capability tool by its own resource).
struct DenyOnRecheck {
    inner: kubeclaw_policy::SqlPolicyEngine,
    resource: &'static str,
}

#[async_trait::async_trait]
impl kubeclaw_policy::PolicyEngine for DenyOnRecheck {
    async fn authorize(
        &self,
        req: &kubeclaw_policy::AuthzRequest,
    ) -> anyhow::Result<kubeclaw_policy::Decision> {
        if req.resource.0 == self.resource {
            return Ok(kubeclaw_policy::Decision::Deny {
                reason: "revoked".into(),
            });
        }
        self.inner.authorize(req).await
    }
    async fn effective_grants(
        &self,
        p: PrincipalId,
    ) -> anyhow::Result<kubeclaw_policy::PermissionSet> {
        self.inner.effective_grants(p).await
    }
}

#[tokio::test]
async fn approval_decline_and_invalid_arguments_are_labelled() {
    // Declined approval: `refused_by` is `approval`.
    let w = aw::world(vec![aw::batch("c1"), done()]).await;
    let (turn, id, sha) = aw::start(&w, "c1").await;
    assert_eq!(aw::decide(&w, id, "deny", &sha).await.0, 200);
    aw::finish(&w, turn).await;
    let r = owner(w.alice);
    let turn_id = w
        .deps
        .turn_control
        .activity()
        .visible_summaries(&r, None, None)[0]
        .turn_id
        .clone();
    let v = w
        .deps
        .turn_control
        .activity()
        .turn_view(&r, &turn_id)
        .unwrap();
    assert!(started_of(&v, "c1").is_empty());
    assert_eq!(
        finish_facts(&v, "c1"),
        (
            false,
            Some("approval_declined".into()),
            Some(RefusedBy::Approval)
        )
    );

    // Invalid arguments (`to` is required): no label.
    let bad = vec![
        vec![
            StreamEvent::ToolCall {
                id: "c1".into(),
                name: "mail__send".into(),
                arguments: json!({}),
            },
            StreamEvent::End {
                stop_reason: "tool_use".into(),
            },
        ],
        done(),
    ];
    let w = aw::world(bad).await;
    let turn = aw::spawn_turn(&w, "c1").await;
    aw::finish(&w, turn).await;
    let r = owner(w.alice);
    let turn_id = w
        .deps
        .turn_control
        .activity()
        .visible_summaries(&r, None, None)[0]
        .turn_id
        .clone();
    let v = w
        .deps
        .turn_control
        .activity()
        .turn_view(&r, &turn_id)
        .unwrap();
    assert!(started_of(&v, "c1").is_empty());
    assert_eq!(
        finish_facts(&v, "c1"),
        (false, Some("invalid_call".into()), None)
    );
}

/// `a`, `b` and `c` overlap (all three are in flight together); `c` is held on a gate that never opens.
fn overlapping_cap() -> FakeCapability {
    let rv = Arc::new(Rendezvous::new(3, Duration::from_secs(20)));
    echo_cap(&["a", "b", "c"])
        .with_rendezvous("a", rv.clone())
        .with_rendezvous("b", rv.clone())
        .with_rendezvous("c", rv)
        .with_wait_for("c", Arc::new(Gate::new()))
}

/// Makes the real result of `tool_use_id` unpersistable: a trigger refuses the one `tool` row that names it.
async fn inject_persist_fault(pool: &PgPool, tool_use_id: &str) {
    sqlx::query(&format!(
        "CREATE FUNCTION refuse_{tool_use_id}() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'injected persist fault'; END $$"
    ))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(&format!(
        "CREATE TRIGGER refuse_{tool_use_id} BEFORE INSERT ON message FOR EACH ROW \
         WHEN (NEW.role = 'tool' AND NEW.content::text LIKE '%\"{tool_use_id}\"%' AND NEW.content::text NOT LIKE '%failed%') \
         EXECUTE FUNCTION refuse_{tool_use_id}()"
    ))
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn aborted_batch_closes_every_started_sibling() {
    let cap = overlapping_cap();
    let script = vec![
        batch(vec![
            call("c1", "echo__a", json!({})),
            call("c2", "echo__b", json!({})),
            call("c3", "echo__c", json!({})),
        ]),
        done(),
    ];
    let w = world(script, cap).await;
    sqlx::query(r#"UPDATE capability_manifest SET parallel_tools = '["a","b","c"]'::jsonb WHERE name = 'echo'"#).execute(&w.pool).await.unwrap();
    inject_persist_fault(&w.pool, "c2").await;
    // `a` and `b` finish; the persist of `b` fails; `c` is held in flight and cancelled with the batch.
    let (id, _r) = run(&w).await;
    let v = view(&w, &id);
    for c in ["c1", "c2", "c3"] {
        assert_eq!(
            started_of(&v, c).len(),
            1,
            "{c} was started: {:?}",
            kinds(&v)
        );
        assert_eq!(
            finished_of(&v, c).len(),
            1,
            "{c} has its FINISHED: {:?}",
            kinds(&v)
        );
    }
    assert_eq!(
        finish_facts(&v, "c3"),
        (false, Some("internal_error".into()), None)
    );
    assert_eq!(v.summary.open_tools, 0);
    assert_eq!(outcome(&v), Outcome::Failed);
}

#[tokio::test]
async fn settle_failure_publishes_internal_error() {
    // The admission of `b` errors (an infrastructure failure, not a deny): `b` gets a FINISHED with `internal_error` and no STARTED.
    let script = vec![
        batch(vec![
            call("c1", "echo__a", json!({})),
            call("c2", "echo__b", json!({})),
        ]),
        done(),
    ];
    let w = world_with(script, echo_cap(&["a", "b"]), |d, pool| {
        d.policy = Arc::new(ErrOnRecheck {
            inner: kubeclaw_policy::SqlPolicyEngine::new(pool.clone()),
            resource: "capability:echo/b",
        });
    })
    .await;
    let (id, _r) = run(&w).await;
    let v = view(&w, &id);
    assert_eq!(finish_facts(&v, "c1"), (true, None, None));
    assert!(started_of(&v, "c2").is_empty());
    assert_eq!(
        finish_facts(&v, "c2"),
        (false, Some("internal_error".into()), None)
    );
    assert_eq!(v.summary.open_tools, 0);
}

struct ErrOnRecheck {
    inner: kubeclaw_policy::SqlPolicyEngine,
    resource: &'static str,
}

#[async_trait::async_trait]
impl kubeclaw_policy::PolicyEngine for ErrOnRecheck {
    async fn authorize(
        &self,
        req: &kubeclaw_policy::AuthzRequest,
    ) -> anyhow::Result<kubeclaw_policy::Decision> {
        if req.resource.0 == self.resource {
            anyhow::bail!("policy store down");
        }
        self.inner.authorize(req).await
    }
    async fn effective_grants(
        &self,
        p: PrincipalId,
    ) -> anyhow::Result<kubeclaw_policy::PermissionSet> {
        self.inner.effective_grants(p).await
    }
}

#[tokio::test]
async fn failed_turn_ends_failed() {
    // An empty script: the model call errors.
    let w = world(Vec::new(), echo_cap(&[])).await;
    let (id, _r) = run(&w).await;
    let v = view(&w, &id);
    assert_eq!(outcome(&v), Outcome::Failed);
    assert_eq!(kinds(&v).last(), Some(&"turn.ended"));
}

#[tokio::test]
async fn refused_turn_ends_refused() {
    let cap =
        echo_cap(&[]).with_endpoint_answer("http://gp.test/mcp", PRE, text_result(""), deny_meta());
    let w = world(vec![done()], cap).await;
    seed_guard(&w, "gp", PRE).await;
    let (id, _r) = run(&w).await;
    let v = view(&w, &id);
    assert_eq!(outcome(&v), Outcome::Refused);
    assert!(
        !kinds(&v).contains(&"model.started"),
        "the model never ran: {:?}",
        kinds(&v)
    );
}

#[tokio::test]
async fn cancelled_turn_ends_cancelled() {
    let w = aw::world(vec![aw::batch("c1"), done()]).await;
    let (turn, _id, _sha) = aw::start(&w, "c1").await;
    let _report = w.deps.turn_control.cancel_for_owner(
        &aw::key("c1"),
        &kubeclaw_coordinator::turn::control::Owner::new(w.alice, aw::NATIVE),
        kubeclaw_coordinator::turn::control::Canceller::Principal(w.alice),
    );
    aw::finish(&w, turn).await;
    let r = owner(w.alice);
    let hub = w.deps.turn_control.activity();
    let turn_id = hub.visible_summaries(&r, None, None)[0].turn_id.clone();
    let v = hub.turn_view(&r, &turn_id).unwrap();
    assert_eq!(outcome(&v), Outcome::Cancelled);
    assert_eq!(
        v.summary.pending_approvals,
        0,
        "an ended turn has no pending approval: {:?}",
        kinds(&v)
    );
}

#[tokio::test]
async fn deadline_turn_ends_timed_out() {
    let never = Arc::new(Gate::new());
    let cap = echo_cap(&["a"]).with_wait_for("a", never.clone());
    let w = world_with(
        vec![batch(vec![call("c1", "echo__a", json!({}))]), done()],
        cap,
        |d, _| {
            d.turn_control = Arc::new(TurnControl::new(Duration::from_millis(300)));
        },
    )
    .await;
    let (id, _r) = run(&w).await;
    let v = view(&w, &id);
    assert_eq!(outcome(&v), Outcome::TimedOut);
    assert!(!never.is_open());
}

#[tokio::test]
async fn huge_arguments_do_not_enter_the_ring() {
    let big = "a".repeat(5 * 1024 * 1024);
    let w = world(
        vec![
            batch(vec![call("c1", "echo__a", json!({"x": big}))]),
            done(),
        ],
        echo_cap(&["a"]),
    )
    .await;
    // Detail is only stored for an entry that allows it (erratum E9).
    set_output(&w.pool, true, false).await;
    let (id, r) = run(&w).await;
    r.unwrap();
    let v = view(&w, &id);
    let started = v
        .events
        .iter()
        .find(|e| matches!(e.body, EventBody::ToolStarted { .. }))
        .expect("tool.started");
    match &started.body {
        EventBody::ToolStarted {
            detail: Some(d), ..
        } => {
            assert!(d.arguments_truncated);
            assert!(d.arguments_json.is_empty());
        }
        other => panic!("{other:?}"),
    }
    let total: usize = v
        .events
        .iter()
        .map(|e| {
            project(e, hub(&w).epoch(), Level::Detail, true)
                .to_string()
                .len()
        })
        .sum();
    assert!(
        total < 200_000,
        "the stored events stay small: {total} bytes"
    );
}

async fn set_output(pool: &PgPool, detail: bool, members: bool) {
    sqlx::query("UPDATE channel_instance SET output = $2 WHERE id = $1")
        .bind(CHAN)
        .bind(json!({"activity_detail": detail, "activity_members": members}))
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn detail_flag_is_read_once_at_open() {
    let never = Arc::new(Gate::new());
    let cap = echo_cap(&["a"]).with_wait_for("a", never.clone());
    let w = world(
        vec![
            batch(vec![call("c1", "echo__a", json!({}))]),
            done(),
            done(),
        ],
        cap,
    )
    .await;
    set_output(&w.pool, true, true).await;
    let ctx = turn_ctx(&w.pool, w.alice, CHAN, "c1").await;
    let conv = ctx.conversation.0;
    let id = ctx.turn_id.0.clone();
    let deps = w.deps.clone();
    let first =
        tokio::spawn(async move { run_turn(&deps, ctx, Some("go".into()), Vec::new()).await });
    // Wait until the entry exists and the call is held, then flip both settings off: the open entry keeps them.
    tokio::time::timeout(HANG, async {
        while hub(&w)
            .turn_view(&owner(w.alice), &id)
            .is_none_or(|v| v.summary.open_tools == 0)
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the call started");
    set_output(&w.pool, false, false).await;
    let member = Reader {
        principal: PrincipalId(uuid::Uuid::new_v4()),
        admin: false,
        members: HashSet::from([conv]),
    };
    assert_eq!(
        hub(&w)
            .turn_view(&owner(w.alice), &id)
            .unwrap()
            .summary
            .level,
        Level::Detail,
        "detail was on when the turn opened"
    );
    assert_eq!(
        hub(&w).visible_summaries(&member, None, None).len(),
        1,
        "members_allowed was on when the turn opened"
    );
    never.open();
    tokio::time::timeout(HANG, first)
        .await
        .expect("no hang")
        .unwrap()
        .unwrap();
    // The next turn reads the new settings.
    let ctx2 = turn_ctx(&w.pool, w.alice, CHAN, "c1").await;
    let id2 = ctx2.turn_id.0.clone();
    tokio::time::timeout(
        HANG,
        run_turn(&w.deps, ctx2, Some("again".into()), Vec::new()),
    )
    .await
    .expect("no hang")
    .unwrap();
    assert_eq!(
        hub(&w)
            .turn_view(&owner(w.alice), &id2)
            .unwrap()
            .summary
            .level,
        Level::Status
    );
    let seen: Vec<String> = hub(&w)
        .visible_summaries(&member, None, None)
        .into_iter()
        .map(|s| s.turn_id)
        .collect();
    assert_eq!(
        seen,
        std::slice::from_ref(&id),
        "only the first turn (members_allowed at its open) is visible to a member"
    );
}

#[tokio::test]
async fn approval_pending_then_resolved_reach_the_entry() {
    let w = aw::world(vec![aw::batch("c1"), done()]).await;
    let (turn, id, sha) = aw::start(&w, "c1").await;
    let hub = w.deps.turn_control.activity();
    let r = owner(w.alice);
    let turn_id = hub.visible_summaries(&r, None, None)[0].turn_id.clone();
    let v = hub.turn_view(&r, &turn_id).unwrap();
    let pending = v.events.iter().find_map(|e| {
        if let EventBody::ApprovalPending {
            approval_id,
            parked,
            ..
        } = &e.body
        {
            Some((*approval_id, *parked))
        } else {
            None
        }
    });
    assert_eq!(pending, Some((id, false)));
    assert_eq!(v.summary.pending_approvals, 1);
    assert_eq!(aw::decide(&w, id, "approve", &sha).await.0, 200);
    aw::finish(&w, turn).await;
    let v = hub.turn_view(&r, &turn_id).unwrap();
    let resolved = v.events.iter().find_map(|e| {
        if let EventBody::ApprovalResolved {
            approval_id, state, ..
        } = &e.body
        {
            Some((*approval_id, state.clone()))
        } else {
            None
        }
    });
    assert_eq!(resolved, Some((id, "approved".to_string())));
    assert_eq!(v.summary.pending_approvals, 0);
    assert_eq!(finish_facts(&v, "c1"), (true, None, None));
    assert_eq!(started_of(&v, "c1").len(), 1);
}

#[tokio::test]
async fn rationale_appears_only_in_detail_fields() {
    let w = world(
        vec![
            batch(vec![call(
                "c1",
                "echo__a",
                json!({"kubeclaw_rationale": "because reasons"}),
            )]),
            done(),
        ],
        echo_cap(&["a"]),
    )
    .await;
    // Detail is only stored for an entry that allows it (erratum E9).
    set_output(&w.pool, true, false).await;
    let (id, r) = run(&w).await;
    r.unwrap();
    let v = view(&w, &id);
    let ev = v
        .events
        .iter()
        .find(|e| matches!(e.body, EventBody::ToolStarted { .. }))
        .unwrap();
    match &ev.body {
        EventBody::ToolStarted {
            detail: Some(d), ..
        } => {
            assert_eq!(d.rationale.as_deref(), Some("because reasons"));
            assert!(
                !d.arguments_json.contains("because"),
                "the rationale left the arguments"
            );
        }
        other => panic!("{other:?}"),
    }
    let status = project(ev, hub(&w).epoch(), Level::Status, true).to_string();
    assert!(!status.contains("because reasons"), "{status}");
    let detail = project(ev, hub(&w).epoch(), Level::Detail, true).to_string();
    assert!(detail.contains("because reasons"), "{detail}");
}

// ---------- background tasks ----------

fn job_ok() -> JobResult {
    JobResult::Ok(json!({"content": [{"type": "text", "text": "ok"}], "isError": false}))
}

struct TaskW {
    w: W,
    never: Arc<Gate>,
    fake: Arc<FakeJobRunner>,
}

/// A turn that starts the background tool `slow` and then holds in `echo__a`, so the entry is live while the job settles.
async fn task_world() -> TaskW {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let t = common::task_world(&pool, json!({"tasks": true}), true).await;
    common::insert_background_tool(&pool, "slow", 3600, json!({})).await;
    grant_both(&pool, &t.principal, CHAN, "tool:slow").await;
    let never = Arc::new(Gate::new());
    let cap = echo_cap(&["a"]).with_wait_for("a", never.clone());
    let fake = Arc::new(FakeJobRunner::new(Default::default()));
    let script = vec![
        batch(vec![call("c1", "slow", json!({}))]),
        batch(vec![call("c2", "echo__a", json!({}))]),
        done(),
    ];
    let mut d = rich_deps(
        pool.clone(),
        Arc::new(FakeLlm::scripted(script)),
        Arc::new(cap),
        Arc::new(RecordingSink::default()),
    );
    d.jobs = fake.clone();
    d.background = Arc::new(kubeclaw_coordinator::task::background::BackgroundJobs::new(
        kubeclaw_coordinator::config::BackgroundConfig {
            poll_interval: Duration::from_millis(10),
            ..Default::default()
        },
    ));
    TaskW {
        w: W {
            pool,
            _g: g,
            alice: t.principal,
            deps: Arc::new(d),
        },
        never,
        fake,
    }
}

/// Starts the turn and waits until it is held in `echo__a` with the job started.
async fn start_held(
    t: &TaskW,
) -> (
    String,
    tokio::task::JoinHandle<anyhow::Result<RouteOutcome>>,
    uuid::Uuid,
) {
    let w = &t.w;
    let ctx = turn_ctx(&w.pool, w.alice, CHAN, "c1").await;
    let id = ctx.turn_id.0.clone();
    let deps = w.deps.clone();
    let handle =
        tokio::spawn(async move { run_turn(&deps, ctx, Some("go".into()), Vec::new()).await });
    let task_id = tokio::time::timeout(HANG, async {
        loop {
            if let Some(v) = hub(w).turn_view(&owner(w.alice), &id) {
                let started = v.events.iter().find_map(|e| {
                    if let EventBody::TaskStarted {
                        task_id, source, ..
                    } = &e.body
                    {
                        Some((*task_id, source.clone()))
                    } else {
                        None
                    }
                });
                if let (Some((tid, source)), true) = (started, started_of(&v, "c2").len() == 1) {
                    assert_eq!(source, "job");
                    return tid;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("task.started reached the origin entry");
    (id, handle, task_id)
}

fn settled(w: &W, turn: &str) -> Vec<(uuid::Uuid, String)> {
    view(w, turn)
        .events
        .iter()
        .filter_map(|e| {
            if let EventBody::TaskSettled { task_id, status } = &e.body {
                Some((*task_id, status.clone()))
            } else {
                None
            }
        })
        .collect()
}

#[tokio::test]
async fn task_started_and_settled_reach_the_origin_entry() {
    let t = task_world().await;
    let (id, handle, task_id) = start_held(&t).await;
    t.fake.script_observations(
        kubeclaw_store::task::TaskId(task_id),
        vec![Ok(kubeclaw_coordinator::jobs::BgObservation::Finished {
            exit_code: 0,
            reason: None,
            fed: true,
        })],
    );
    t.fake
        .script_collect(kubeclaw_store::task::TaskId(task_id), vec![Ok(job_ok())]);
    tokio::time::timeout(HANG, async {
        while settled(&t.w, &id).is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("task.settled reached the entry");
    assert_eq!(settled(&t.w, &id), [(task_id, "completed".to_string())]);
    t.never.open();
    tokio::time::timeout(HANG, handle)
        .await
        .expect("no hang")
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn cancel_route_settles_the_task_cancelled() {
    let t = task_world().await;
    let (id, handle, task_id) = start_held(&t).await;
    kubeclaw_store::seed_admin(&t.w.pool, "root", "pw-root-admin-1")
        .await
        .unwrap();
    let addr =
        common::spawn_admin_server_tuned(t.w.pool.clone(), t.w.deps.turn_control.clone(), |s| s)
            .await;
    let token = common::http_login(addr, "root", "pw-root-admin-1").await;
    let r = reqwest::Client::new()
        .post(format!("http://{addr}/admin/tasks/{task_id}/cancel"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 200);
    assert_eq!(settled(&t.w, &id), [(task_id, "cancelled".to_string())]);
    t.never.open();
    tokio::time::timeout(HANG, handle)
        .await
        .expect("no hang")
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn task_settling_after_the_turn_ended_is_shown() {
    let t = task_world().await;
    let (id, handle, task_id) = start_held(&t).await;
    // The turn ends first; the job outlives it.
    t.never.open();
    tokio::time::timeout(HANG, handle)
        .await
        .expect("no hang")
        .unwrap()
        .unwrap();
    assert!(view(&t.w, &id).summary.ended);
    assert!(settled(&t.w, &id).is_empty());
    t.fake.script_observations(
        kubeclaw_store::task::TaskId(task_id),
        vec![Ok(kubeclaw_coordinator::jobs::BgObservation::Finished {
            exit_code: 0,
            reason: None,
            fed: true,
        })],
    );
    t.fake
        .script_collect(kubeclaw_store::task::TaskId(task_id), vec![Ok(job_ok())]);
    tokio::time::timeout(HANG, async {
        while settled(&t.w, &id).is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("task.settled reached the ended entry");
    assert_eq!(settled(&t.w, &id), [(task_id, "completed".to_string())]);
    let v = view(&t.w, &id);
    assert!(v.summary.ended, "the entry stays ended");
    assert!(matches!(outcome(&v), Outcome::Completed));
    let k = kinds(&v);
    let at = |kind: &str| k.iter().position(|x| *x == kind).unwrap();
    assert!(at("task.started") < at("turn.ended") && at("turn.ended") < at("task.settled"), "{k:?}");
}

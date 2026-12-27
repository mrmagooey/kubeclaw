//! The per-task NetworkPolicy sweep (docs/specs/2026-12-24-v2-task-target-scope.md TS36 to TS38, TS41) over the fake runner and a real
//! database. The delete guards of the real runner are proven in the library tests (`jobs::k8s::scope_sweep_tests`).

mod common;

use common::*;
use futures::FutureExt;
use ipnet::IpNet;
use kubeclaw_broker::TargetScope;
use kubeclaw_coordinator::config::{BackgroundConfig, CoordinatorMode};
use kubeclaw_coordinator::jobs::k8s::scope_policy::{
    build, policy_names, PolicySet, LABEL_MANAGED_BY, LABEL_SCOPE, LABEL_SCOPE_POLICY,
};
use kubeclaw_coordinator::jobs::{FakeJobRunner, JobRunner};
use kubeclaw_coordinator::leader::LeaderGate;
use kubeclaw_coordinator::singletons::Singletons;
use kubeclaw_coordinator::task::background::BackgroundJobs;
use kubeclaw_coordinator::task::scope_policy_sweep::{self, MAX_CHANGES};
use kubeclaw_coordinator::turn::control::{TaskNetworkPolicies, TurnControl};
use kubeclaw_coordinator::turn::dead_owner::NoProbe;
use kubeclaw_coordinator::turn::TurnDeps;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

/// The gauge is process-wide and every test sweeps: one test at a time.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct W {
    _serial: tokio::sync::MutexGuard<'static, ()>,
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    deps: Arc<TurnDeps>,
    fake: Arc<FakeJobRunner>,
    t: TaskWorld,
}

fn deny(list: &[&str]) -> Vec<IpNet> {
    list.iter().map(|c| c.parse().unwrap()).collect()
}

/// The allow-list most tests run under: it covers the scope of `scope_value()`.
const DEFAULT_ALLOW: &[&str] = &["10.0.0.0/8"];

fn deps_with(
    pool: &PgPool,
    fake: &Arc<FakeJobRunner>,
    gate: LeaderGate,
    on: bool,
    deny: Vec<IpNet>,
) -> Arc<TurnDeps> {
    deps_with_allow(pool, fake, gate, on, deny, self::deny(DEFAULT_ALLOW))
}

fn deps_with_allow(
    pool: &PgPool,
    fake: &Arc<FakeJobRunner>,
    gate: LeaderGate,
    on: bool,
    deny: Vec<IpNet>,
    allow: Vec<IpNet>,
) -> Arc<TurnDeps> {
    deps_sharing(pool, fake, gate, on, deny, allow, None)
}

/// `background` carries the owed set; pass the one of an earlier pass to continue it.
fn deps_sharing(
    pool: &PgPool,
    fake: &Arc<FakeJobRunner>,
    gate: LeaderGate,
    on: bool,
    deny: Vec<IpNet>,
    allow: Vec<IpNet>,
    background: Option<Arc<BackgroundJobs>>,
) -> Arc<TurnDeps> {
    let mut d = test_deps(pool.clone());
    d.jobs = fake.clone();
    d.turn_control = Arc::new(
        TurnControl::new(Duration::from_secs(60)).with_task_network_policies(TaskNetworkPolicies {
            enabled: on,
            deny,
            allow,
        }),
    );
    d.background = background.unwrap_or_else(|| {
        Arc::new(
            BackgroundJobs::new(BackgroundConfig::default())
                .with_instance_id(Uuid::new_v4())
                .with_singletons(Singletons::new(
                    gate,
                    CoordinatorMode::Active,
                    Arc::new(NoProbe),
                )),
        )
    });
    Arc::new(d)
}

async fn world() -> W {
    let serial = SERIAL.lock().await;
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let t = task_world(&pool, json!({"tasks": true}), true).await;
    let fake = Arc::new(FakeJobRunner::new(Default::default()));
    let deps = deps_with(
        &pool,
        &fake,
        LeaderGate::always(),
        true,
        deny(&["169.254.0.0/16"]),
    );
    W {
        _serial: serial,
        pool,
        _g: g,
        deps,
        fake,
        t,
    }
}

fn scope_value() -> Value {
    json!({"targets": [{"cidr": "10.20.30.0/24", "ports": [22]}]})
}

fn scope() -> TargetScope {
    TargetScope::parse(&scope_value()).unwrap()
}

/// A running capability task that is the root of `scope_value()`.
async fn running_root(w: &W) -> Uuid {
    let row = create_task_row(
        &w.pool,
        w.t.principal,
        "chan-1",
        "c1",
        "echo",
        &format!("t-{}", Uuid::new_v4()),
        None,
    )
    .await;
    sqlx::query("UPDATE task SET target_scope = $2, target_scope_root = id WHERE id = $1")
        .bind(row.id.0)
        .bind(scope_value())
        .execute(&w.pool)
        .await
        .unwrap();
    row.id.0
}

/// A running task that inherited the scope of `root` (a capability task copied under a scoped run). It has no `parent_task_id`: a child
/// is cancelled when its capability parent ends, a copy outlives the root row.
async fn running_copy(w: &W, root: Uuid) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, conversation_ref, \
         conversation_id, origin_turn_id, description, deadline_at, parent_task_id, target_scope, target_scope_root) \
         SELECT $1, 'agent', 'general', $2, $2, principal, channel_instance_id, conversation_ref, conversation_id, 'turn-1', 'copy', \
         now() + interval '1 hour', NULL, target_scope, target_scope_root FROM task WHERE id = $3",
    )
    .bind(id)
    .bind(format!("agent:{id}"))
    .bind(root)
    .execute(&w.pool)
    .await
    .unwrap();
    id
}

async fn cancel(w: &W, id: Uuid) {
    sqlx::query("UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'test' WHERE id = $1")
        .bind(id)
        .execute(&w.pool)
        .await
        .unwrap();
}

async fn complete(w: &W, id: Uuid) {
    sqlx::query("UPDATE task SET status = 'completed', ended_at = now(), result_preview = 'ok', result_is_error = false, delivery_status = 'pending' WHERE id = $1")
        .bind(id)
        .execute(&w.pool)
        .await
        .unwrap();
}

fn set_for(root: Uuid, dns: bool, deny_list: &[&str]) -> PolicySet {
    build(
        root,
        &scope(),
        &self::deny(deny_list),
        &self::deny(DEFAULT_ALLOW),
        dns,
    )
    .unwrap()
}

/// The policies of `root` as the operator's deny ranges at pod start made them.
async fn ensure(w: &W, root: Uuid, dns: bool) {
    w.fake
        .task_policy_ensure(root, &set_for(root, dns, &["169.254.0.0/16"]))
        .await
        .unwrap();
}

async fn names(w: &W) -> Vec<String> {
    let mut v: Vec<String> = w
        .fake
        .task_policies()
        .await
        .unwrap()
        .into_iter()
        .map(|p| p.name)
        .collect();
    v.sort();
    v
}

fn ops(w: &W) -> Vec<(String, String)> {
    w.fake
        .policy_ops()
        .into_iter()
        .filter(|(op, _)| op != "list")
        .collect()
}

#[tokio::test]
async fn the_sweep_deletes_policies_of_an_ended_engagement() {
    let w = world().await;
    let root = running_root(&w).await;
    ensure(&w, root, true).await;
    assert_eq!(names(&w).await.len(), 2);
    let report = scope_policy_sweep::sweep_once(&w.deps).await.unwrap();
    assert_eq!((report.deleted, report.kept), (0, 2), "running: both kept");
    cancel(&w, root).await;
    let report = scope_policy_sweep::sweep_once(&w.deps).await.unwrap();
    assert_eq!((report.deleted, report.kept), (2, 0));
    assert!(names(&w).await.is_empty());
}

#[tokio::test]
async fn the_sweep_keeps_policies_while_a_task_with_the_root_runs() {
    let w = world().await;
    let root = running_root(&w).await;
    let copy = running_copy(&w, root).await;
    ensure(&w, root, false).await;
    // The root row completes first (cancelling it would take its children with it).
    complete(&w, root).await;
    let report = scope_policy_sweep::sweep_once(&w.deps).await.unwrap();
    assert_eq!(
        (report.deleted, report.kept),
        (0, 1),
        "the copy outlives the root row and keeps the policy"
    );
    assert_eq!(names(&w).await.len(), 1);
    cancel(&w, copy).await;
    let report = scope_policy_sweep::sweep_once(&w.deps).await.unwrap();
    assert_eq!(report.deleted, 1);
    assert!(names(&w).await.is_empty());
}

#[tokio::test]
async fn the_sweep_deletes_a_policy_for_a_root_with_no_row() {
    let w = world().await;
    let ghost = Uuid::new_v4();
    ensure(&w, ghost, true).await;
    let report = scope_policy_sweep::sweep_once(&w.deps).await.unwrap();
    assert_eq!(report.deleted, 2);
    assert!(names(&w).await.is_empty());
}

#[tokio::test]
async fn the_sweep_replaces_a_stale_hash_deleting_before_creating() {
    let w = world().await;
    let root = running_root(&w).await;
    ensure(&w, root, true).await;
    let old = w.fake.policy_hash(&policy_names(root).0).unwrap();
    // The operator changed the deny list and restarted.
    let deps = deps_with(
        &w.pool,
        &w.fake,
        LeaderGate::always(),
        true,
        deny(&["169.254.0.0/16", "10.20.30.128/25"]),
    );
    let before = ops(&w).len();
    let report = scope_policy_sweep::sweep_once(&deps).await.unwrap();
    assert_eq!((report.replaced, report.deleted, report.kept), (2, 0, 0));
    let (main, dns) = policy_names(root);
    let new = set_for(root, true, &["169.254.0.0/16", "10.20.30.128/25"]);
    assert_ne!(old, new.hash);
    assert_eq!(w.fake.policy_hash(&main), Some(new.hash.clone()));
    assert_eq!(w.fake.policy_hash(&dns), Some(new.hash));
    let seq: Vec<(String, String)> = ops(&w).split_off(before);
    let pos = |op: &str, name: &str| seq.iter().position(|(o, n)| o == op && n == name).unwrap();
    assert!(pos("delete", &main) < pos("create", &main), "{seq:?}");
    assert!(pos("delete", &dns) < pos("create", &dns), "{seq:?}");
    // A second sweep finds the hashes equal and changes nothing.
    let report = scope_policy_sweep::sweep_once(&deps).await.unwrap();
    assert_eq!((report.replaced, report.deleted, report.kept), (0, 0, 2));
}

/// A leader whose deny list changed since the policies were made, so every policy of a running root needs replacing.
fn changed_deny(w: &W) -> Arc<TurnDeps> {
    deps_with(
        &w.pool,
        &w.fake,
        LeaderGate::always(),
        true,
        deny(&["169.254.0.0/16", "10.20.30.128/25"]),
    )
}

#[tokio::test]
async fn a_replacement_whose_create_failed_is_created_on_the_next_pass() {
    let w = world().await;
    let root = running_root(&w).await;
    ensure(&w, root, true).await;
    let deps = changed_deny(&w);
    w.fake.set_policy_ensure_fails(true);
    let report = scope_policy_sweep::sweep_once(&deps).await.unwrap();
    assert_eq!(
        (report.replaced, report.errors),
        (0, 2),
        "a failed create is an error, not a replacement"
    );
    assert!(names(&w).await.is_empty(), "the old policies are gone");
    // The API recovers: the next pass creates what is owed, without any pod start.
    w.fake.set_policy_ensure_fails(false);
    let report = scope_policy_sweep::sweep_once(&deps).await.unwrap();
    assert_eq!((report.replaced, report.errors), (2, 0));
    let new = set_for(root, true, &["169.254.0.0/16", "10.20.30.128/25"]);
    let (main, dns) = policy_names(root);
    assert_eq!(w.fake.policy_hash(&main), Some(new.hash.clone()));
    assert_eq!(w.fake.policy_hash(&dns), Some(new.hash));
    // Nothing is owed any more.
    let before = ops(&w).len();
    let report = scope_policy_sweep::sweep_once(&deps).await.unwrap();
    assert_eq!((report.replaced, report.errors, report.kept), (0, 0, 2));
    assert_eq!(ops(&w).len(), before);
}

#[tokio::test]
async fn an_owed_policy_of_a_root_that_ended_is_dropped_not_created() {
    let w = world().await;
    let root = running_root(&w).await;
    ensure(&w, root, false).await;
    let deps = changed_deny(&w);
    w.fake.set_policy_ensure_fails(true);
    let report = scope_policy_sweep::sweep_once(&deps).await.unwrap();
    assert_eq!((report.replaced, report.errors), (0, 1));
    cancel(&w, root).await;
    w.fake.set_policy_ensure_fails(false);
    let before = ops(&w).len();
    for _ in 0..2 {
        scope_policy_sweep::sweep_once(&deps).await.unwrap();
    }
    assert!(names(&w).await.is_empty(), "no policy for an ended root");
    assert_eq!(
        ops(&w).len(),
        before,
        "no create call was made: {:?}",
        ops(&w)
    );
}

#[tokio::test]
async fn a_replaced_dns_policy_stays_the_dns_policy_alone() {
    let w = world().await;
    let root = running_root(&w).await;
    ensure(&w, root, true).await;
    let (main, dns) = policy_names(root);
    // Only the dns policy is stale (a half-finished earlier replacement).
    w.fake.seed_policy(
        &dns,
        "stale",
        &[
            (LABEL_MANAGED_BY, "kubeclaw"),
            (LABEL_SCOPE, &root.to_string()),
            (LABEL_SCOPE_POLICY, "dns"),
        ],
    );
    let main_hash = w.fake.policy_hash(&main).unwrap();
    let report = scope_policy_sweep::sweep_once(&w.deps).await.unwrap();
    assert_eq!((report.replaced, report.kept), (1, 1));
    assert_eq!(w.fake.policy_hash(&dns), Some(main_hash));
    assert_eq!(
        w.fake
            .policy_labels(&dns)
            .unwrap()
            .get(LABEL_SCOPE_POLICY)
            .map(String::as_str),
        Some("dns")
    );
}

#[tokio::test]
async fn a_target_now_inside_a_deny_range_deletes_instead_of_replacing_and_stops_warm_rows() {
    let w = world().await;
    let root = running_root(&w).await;
    ensure(&w, root, true).await;
    // A warm row of the root's task and one of an unrelated task.
    let other = create_task_row(
        &w.pool,
        w.t.principal,
        "chan-1",
        "c1",
        "echo",
        "other",
        None,
    )
    .await
    .id
    .0;
    for (task, pod) in [(root, "warm-root"), (other, "warm-other")] {
        sqlx::query(
            "INSERT INTO warm_sandbox (id, sandbox, principal, conversation_id, task_id, pod_name, fingerprint, state, expires_at, generation) \
             VALUES (gen_random_uuid(), 'sb', $1, $2, $3, $4, 'fp', 'ready', now() + interval '1 hour', 1)",
        )
        .bind(w.t.principal.0)
        .bind(w.t.conv.0)
        .bind(task)
        .bind(pod)
        .execute(&w.pool)
        .await
        .unwrap();
    }
    let deps = deps_with(
        &w.pool,
        &w.fake,
        LeaderGate::always(),
        true,
        deny(&["169.254.0.0/16", "10.20.30.0/24"]),
    );
    let before = ops(&w).len();
    let report = scope_policy_sweep::sweep_once(&deps).await.unwrap();
    assert_eq!((report.deleted, report.replaced), (2, 0));
    assert!(names(&w).await.is_empty());
    assert!(
        ops(&w)
            .split_off(before)
            .iter()
            .all(|(op, _)| op == "delete"),
        "a denied target is deleted, never re-created: {:?}",
        ops(&w)
    );
    let states: Vec<(String, String)> =
        sqlx::query_as("SELECT pod_name, state FROM warm_sandbox ORDER BY pod_name")
            .fetch_all(&w.pool)
            .await
            .unwrap();
    assert_eq!(
        states,
        vec![
            ("warm-other".to_string(), "ready".to_string()),
            ("warm-root".to_string(), "stopping".to_string())
        ]
    );
}

#[tokio::test]
async fn the_sweep_never_creates_a_policy_for_a_root_with_no_policy() {
    let w = world().await;
    let _running = running_root(&w).await;
    let report = scope_policy_sweep::sweep_once(&w.deps).await.unwrap();
    assert_eq!(report, Default::default());
    assert!(ops(&w).is_empty(), "no create, no delete: {:?}", ops(&w));
    // A deny-list change with no policy to replace creates nothing either.
    let deps = deps_with(
        &w.pool,
        &w.fake,
        LeaderGate::always(),
        true,
        deny(&["169.254.0.0/16", "10.20.30.128/25"]),
    );
    scope_policy_sweep::sweep_once(&deps).await.unwrap();
    assert!(ops(&w).is_empty());
}

#[tokio::test]
async fn the_sweep_leaves_unlabelled_and_non_kc_task_policies_alone() {
    let w = world().await;
    let (a, b, c, d) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    let managed = (LABEL_MANAGED_BY, "kubeclaw");
    // Not listed at all: a kc-task name without the managed-by label, and one with no labels.
    w.fake.seed_policy(
        &policy_names(a).0,
        "h",
        &[
            (LABEL_SCOPE, &a.to_string()),
            (LABEL_SCOPE_POLICY, "egress"),
        ],
    );
    w.fake.seed_policy(&policy_names(b).0, "h", &[]);
    // Listed but not a policy the sweep may judge: a foreign name, a name whose root differs from the label, an unknown kind.
    w.fake.seed_policy(
        "netpol-of-someone-else",
        "h",
        &[
            managed,
            (LABEL_SCOPE, &c.to_string()),
            (LABEL_SCOPE_POLICY, "egress"),
        ],
    );
    w.fake.seed_policy(
        &policy_names(c).0,
        "h",
        &[
            managed,
            (LABEL_SCOPE, &d.to_string()),
            (LABEL_SCOPE_POLICY, "egress"),
        ],
    );
    w.fake.seed_policy(
        &policy_names(d).1,
        "h",
        &[
            managed,
            (LABEL_SCOPE, &d.to_string()),
            (LABEL_SCOPE_POLICY, "egress"),
        ],
    );
    let report = scope_policy_sweep::sweep_once(&w.deps).await.unwrap();
    assert_eq!(report, Default::default());
    assert!(ops(&w).is_empty(), "{:?}", ops(&w));
    for name in [
        policy_names(a).0,
        policy_names(b).0,
        "netpol-of-someone-else".to_string(),
        policy_names(c).0,
        policy_names(d).1,
    ] {
        assert!(w.fake.policy_hash(&name).is_some(), "{name} is still there");
    }
}

#[tokio::test]
async fn a_list_error_changes_nothing() {
    let w = world().await;
    let ghost = Uuid::new_v4();
    ensure(&w, ghost, false).await;
    w.fake.set_policy_forbidden(true);
    assert!(scope_policy_sweep::sweep_once(&w.deps).await.is_err());
    w.fake.set_policy_forbidden(false);
    assert_eq!(names(&w).await, vec![policy_names(ghost).0]);
    assert!(
        ops(&w).iter().all(|(op, _)| op == "create"),
        "{:?}",
        ops(&w)
    );
}

#[tokio::test]
async fn a_runner_without_policy_operations_is_a_quiet_no_op() {
    let w = world().await;
    let mut d = test_deps(w.pool.clone());
    d.jobs = Arc::new(kubeclaw_coordinator::jobs::disabled::DisabledJobRunner);
    d.turn_control = w.deps.turn_control.clone();
    let report = scope_policy_sweep::sweep_once(&Arc::new(d)).await.unwrap();
    assert_eq!(report, Default::default());
}

#[tokio::test]
async fn the_gate_off_means_no_sweep_and_no_list_call() {
    let w = world().await;
    let ghost = Uuid::new_v4();
    ensure(&w, ghost, false).await;
    let off = deps_with(
        &w.pool,
        &w.fake,
        LeaderGate::always(),
        false,
        deny(&["169.254.0.0/16"]),
    );
    assert_eq!(
        scope_policy_sweep::sweep_once(&off).await.unwrap(),
        Default::default()
    );
    scope_policy_sweep::tick(&off).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(w
        .fake
        .policy_ops()
        .iter()
        .all(|(op, _)| op != "list" && op != "delete"));
    assert!(
        off.background
            .scope_policy_sweep_due(Duration::from_secs(3600)),
        "the gate-off tick kept the timer"
    );
    assert_eq!(names(&w).await.len(), 1);
}

async fn until<F: std::future::Future<Output = bool>>(what: &str, mut f: impl FnMut() -> F) {
    for _ in 0..200 {
        if f().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("timed out waiting for {what}");
}

#[tokio::test]
async fn the_sweep_is_leader_only_and_the_first_leader_tick_sweeps_at_once() {
    let w = world().await;
    let ghost = Uuid::new_v4();
    ensure(&w, ghost, false).await;
    let hour = Duration::from_secs(3600);
    let follower = deps_with(
        &w.pool,
        &w.fake,
        LeaderGate::follower(),
        true,
        deny(&["169.254.0.0/16"]),
    );
    scope_policy_sweep::tick(&follower).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(names(&w).await.len(), 1, "a follower deletes nothing");
    assert!(
        follower.background.scope_policy_sweep_due(hour),
        "and keeps its timer, so it sweeps when promoted"
    );
    let leader = deps_with(
        &w.pool,
        &w.fake,
        LeaderGate::always(),
        true,
        deny(&["169.254.0.0/16"]),
    );
    scope_policy_sweep::tick(&leader).await;
    until("the leader's sweep", || async {
        names(&w).await.is_empty()
    })
    .await;
    assert!(
        !leader.background.scope_policy_sweep_due(hour),
        "the leader's tick consumed the timer"
    );
}

#[tokio::test]
async fn the_sweep_is_bounded_and_a_panic_is_recovered() {
    let w = world().await;
    for _ in 0..MAX_CHANGES + 7 {
        ensure(&w, Uuid::new_v4(), false).await;
    }
    let r = scope_policy_sweep::sweep_once(&w.deps).await.unwrap();
    assert_eq!(r.deleted, MAX_CHANGES, "one pass changes at most the bound");
    assert_eq!(names(&w).await.len(), 7);
    let r = scope_policy_sweep::sweep_once(&w.deps).await.unwrap();
    assert_eq!(r.deleted, 7, "the next pass resumes");

    // A panic inside the sweep (here: the runner's list) does not escape the tick, and the next sweep works.
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    w.fake.set_policy_list_hook(Some(Arc::new(move || {
        let seen = seen.clone();
        async move {
            seen.fetch_add(1, Ordering::SeqCst);
            panic!("scripted panic in the policy list");
        }
        .boxed()
    })));
    ensure(&w, Uuid::new_v4(), false).await;
    scope_policy_sweep::tick(&w.deps).await;
    until("the panicking sweep", || async {
        calls.load(Ordering::SeqCst) == 1
    })
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    w.fake.set_policy_list_hook(None);
    assert_eq!(
        names(&w).await.len(),
        1,
        "the panicked sweep deleted nothing"
    );
    assert_eq!(
        scope_policy_sweep::sweep_once(&w.deps)
            .await
            .unwrap()
            .deleted,
        1
    );
}

/// The order of the two reads: a root whose first task starts (row, then policy) between the sweep's reads must keep its policy.
#[tokio::test]
async fn a_task_starting_between_the_two_reads_keeps_its_policy() {
    let w = world().await;
    // The hook runs at the start of the list call: the task row appears, then its policy. A sweep that read the store BEFORE the list
    // would see no running row for a listed policy and delete it.
    let started: Arc<std::sync::Mutex<Option<Uuid>>> = Arc::default();
    let (fake, started_in, pool, principal) = (
        w.fake.clone(),
        started.clone(),
        w.pool.clone(),
        w.t.principal,
    );
    w.fake.set_policy_list_hook(Some(Arc::new(move || {
        let (fake, started, pool) = (fake.clone(), started_in.clone(), pool.clone());
        async move {
            if started.lock().unwrap().is_some() {
                return;
            }
            let row = create_task_row(&pool, principal, "chan-1", "c1", "echo", "late", None).await;
            sqlx::query("UPDATE task SET target_scope = $2, target_scope_root = id WHERE id = $1")
                .bind(row.id.0)
                .bind(scope_value())
                .execute(&pool)
                .await
                .unwrap();
            let root = row.id.0;
            fake.task_policy_ensure(root, &set_for(root, false, &["169.254.0.0/16"]))
                .await
                .unwrap();
            *started.lock().unwrap() = Some(root);
        }
        .boxed()
    })));
    let report = scope_policy_sweep::sweep_once(&w.deps).await.unwrap();
    let root = started.lock().unwrap().expect("the hook ran");
    assert_eq!((report.deleted, report.kept), (0, 1));
    assert!(
        w.fake.policy_hash(&policy_names(root).0).is_some(),
        "the new task's policy survived the sweep"
    );
}

#[tokio::test]
async fn two_sweeps_and_an_ensure_converge() {
    let w = world().await;
    let root = running_root(&w).await;
    ensure(&w, root, true).await;
    let newer = deps_with(
        &w.pool,
        &w.fake,
        LeaderGate::always(),
        true,
        deny(&["169.254.0.0/16", "10.20.30.128/25"]),
    );
    let want = set_for(root, true, &["169.254.0.0/16", "10.20.30.128/25"]);
    let ens = {
        let (fake, want) = (w.fake.clone(), want.clone());
        async move { fake.task_policy_ensure(root, &want).await.unwrap() }
    };
    let (a, b, _) = tokio::join!(
        scope_policy_sweep::sweep_once(&newer),
        scope_policy_sweep::sweep_once(&newer),
        ens
    );
    a.unwrap();
    b.unwrap();
    // Whatever the interleaving, one more ensure and one more sweep leave exactly the rebuilt policies.
    w.fake.task_policy_ensure(root, &want).await.unwrap();
    scope_policy_sweep::sweep_once(&newer).await.unwrap();
    let (main, dns) = policy_names(root);
    assert_eq!(w.fake.policy_hash(&main), Some(want.hash.clone()));
    assert_eq!(w.fake.policy_hash(&dns), Some(want.hash.clone()));
    assert_eq!(names(&w).await, vec![main, dns]);
}

#[tokio::test]
async fn the_active_gauge_counts_what_is_left() {
    let w = world().await;
    let running = running_root(&w).await;
    ensure(&w, running, true).await;
    ensure(&w, Uuid::new_v4(), false).await;
    scope_policy_sweep::sweep_once(&w.deps).await.unwrap();
    let line = kubeclaw_coordinator::metrics::render_all()
        .lines()
        .find_map(|l| {
            l.strip_prefix("kubeclaw_task_network_policies_active ")
                .map(str::to_string)
        })
        .expect("the gauge renders");
    assert_eq!(line.trim(), "2");
}

#[tokio::test]
async fn a_failed_warm_stop_skips_the_delete_and_the_next_sweep_retries_both() {
    let w = world().await;
    let root = running_root(&w).await;
    ensure(&w, root, false).await;
    let deps = deps_with(
        &w.pool,
        &w.fake,
        LeaderGate::always(),
        true,
        deny(&["169.254.0.0/16", "10.20.30.0/24"]),
    );
    let before = ops(&w).len();
    sqlx::query("ALTER TABLE warm_sandbox RENAME TO warm_sandbox_away")
        .execute(&w.pool)
        .await
        .unwrap();
    let report = scope_policy_sweep::sweep_once(&deps).await.unwrap();
    assert_eq!((report.deleted, report.kept), (0, 1));
    assert_eq!(
        names(&w).await.len(),
        1,
        "the stop failed, so nothing was deleted"
    );
    assert!(ops(&w).split_off(before).is_empty(), "{:?}", ops(&w));
    sqlx::query("ALTER TABLE warm_sandbox_away RENAME TO warm_sandbox")
        .execute(&w.pool)
        .await
        .unwrap();
    let report = scope_policy_sweep::sweep_once(&deps).await.unwrap();
    assert_eq!(report.deleted, 1);
    assert!(names(&w).await.is_empty());
}

#[tokio::test]
async fn a_root_row_purged_while_a_copy_runs_is_still_judged_against_the_current_deny_list() {
    let w = world().await;
    let root = running_root(&w).await;
    let _copy = running_copy(&w, root).await;
    ensure(&w, root, false).await;
    sqlx::query("DELETE FROM task WHERE id = $1")
        .bind(root)
        .execute(&w.pool)
        .await
        .unwrap();
    let deps = deps_with(
        &w.pool,
        &w.fake,
        LeaderGate::always(),
        true,
        deny(&["169.254.0.0/16", "10.20.30.128/25"]),
    );
    let report = scope_policy_sweep::sweep_once(&deps).await.unwrap();
    assert_eq!(
        (report.replaced, report.kept, report.deleted),
        (1, 0, 0),
        "replaced from the copy's scope, not kept blind"
    );
    let want = set_for(root, false, &["169.254.0.0/16", "10.20.30.128/25"]);
    assert_eq!(w.fake.policy_hash(&policy_names(root).0), Some(want.hash));
}

/// A leader whose allow-list is `allow`, with the world's deny list.
fn allowing(w: &W, allow: &[&str]) -> Arc<TurnDeps> {
    deps_with_allow(
        &w.pool,
        &w.fake,
        LeaderGate::always(),
        true,
        deny(&["169.254.0.0/16"]),
        deny(allow),
    )
}

#[tokio::test]
async fn a_policy_whose_target_the_list_no_longer_allows_is_deleted() {
    let w = world().await;
    let root = running_root(&w).await;
    ensure(&w, root, true).await;
    // Controls: the same list, and a wider one, keep both policies and replace nothing.
    for list in [
        DEFAULT_ALLOW,
        &["10.20.30.0/24"][..],
        &["10.0.0.0/8", "192.0.2.0/24"][..],
    ] {
        let before = ops(&w).len();
        let report = scope_policy_sweep::sweep_once(&allowing(&w, list))
            .await
            .unwrap();
        assert_eq!(
            (report.deleted, report.replaced, report.kept),
            (0, 0, 2),
            "{list:?}"
        );
        assert!(ops(&w).split_off(before).is_empty(), "{list:?}");
    }
    // A warm row of the root's task and one of an unrelated task.
    let other = create_task_row(
        &w.pool,
        w.t.principal,
        "chan-1",
        "c1",
        "echo",
        "other",
        None,
    )
    .await
    .id
    .0;
    for (task, pod) in [(root, "warm-root"), (other, "warm-other")] {
        sqlx::query(
            "INSERT INTO warm_sandbox (id, sandbox, principal, conversation_id, task_id, pod_name, fingerprint, state, expires_at, generation) \
             VALUES (gen_random_uuid(), 'sb', $1, $2, $3, $4, 'fp', 'ready', now() + interval '1 hour', 1)",
        )
        .bind(w.t.principal.0)
        .bind(w.t.conv.0)
        .bind(task)
        .bind(pod)
        .execute(&w.pool)
        .await
        .unwrap();
    }
    // The operator narrows the list so it no longer covers the target (a neighbour range, then an empty list).
    for list in [&["10.20.31.0/24"][..], &[][..]] {
        ensure(&w, root, true).await;
        let before = ops(&w).len();
        let report = scope_policy_sweep::sweep_once(&allowing(&w, list))
            .await
            .unwrap();
        assert_eq!(
            (report.deleted, report.replaced, report.kept),
            (2, 0, 0),
            "{list:?}"
        );
        assert!(names(&w).await.is_empty(), "{list:?}");
        assert!(
            ops(&w)
                .split_off(before)
                .iter()
                .all(|(op, _)| op == "delete"),
            "a target no longer allowed is deleted, never re-created"
        );
    }
    let states: Vec<(String, String)> =
        sqlx::query_as("SELECT pod_name, state FROM warm_sandbox ORDER BY pod_name")
            .fetch_all(&w.pool)
            .await
            .unwrap();
    assert_eq!(
        states,
        vec![
            ("warm-other".to_string(), "ready".to_string()),
            ("warm-root".to_string(), "stopping".to_string())
        ]
    );
}

#[tokio::test]
async fn an_owed_entry_the_list_no_longer_allows_is_dropped() {
    let w = world().await;
    let root = running_root(&w).await;
    ensure(&w, root, false).await;
    // The deny list changed, the replacement's create failed: the policy is owed.
    let changed = deps_with(
        &w.pool,
        &w.fake,
        LeaderGate::always(),
        true,
        deny(&["169.254.0.0/16", "10.20.30.128/25"]),
    );
    w.fake.set_policy_ensure_fails(true);
    let report = scope_policy_sweep::sweep_once(&changed).await.unwrap();
    assert_eq!((report.replaced, report.errors), (0, 1));
    w.fake.set_policy_ensure_fails(false);
    // The next pass runs under a list that no longer covers the target: the owed entry is dropped, nothing is created.
    let narrowed = deps_sharing(
        &w.pool,
        &w.fake,
        LeaderGate::always(),
        true,
        deny(&["169.254.0.0/16", "10.20.30.128/25"]),
        deny(&["192.0.2.0/24"]),
        Some(changed.background.clone()),
    );
    let before = ops(&w).len();
    let report = scope_policy_sweep::sweep_once(&narrowed).await.unwrap();
    assert_eq!((report.replaced, report.errors), (0, 0));
    assert!(ops(&w).split_off(before).is_empty(), "{:?}", ops(&w));
    // Allowed again: were the entry still owed, this pass would create it.
    let report = scope_policy_sweep::sweep_once(&changed).await.unwrap();
    assert_eq!((report.replaced, report.errors), (0, 0));
    assert!(
        names(&w).await.is_empty(),
        "the dropped entry was not created"
    );
}

#[tokio::test]
async fn an_ended_roots_policy_is_deleted_as_before() {
    let w = world().await;
    let root = running_root(&w).await;
    ensure(&w, root, true).await;
    cancel(&w, root).await;
    // Whatever the allow-list says, an ended root's policies go.
    let report = scope_policy_sweep::sweep_once(&allowing(&w, &["10.0.0.0/8"]))
        .await
        .unwrap();
    assert_eq!((report.deleted, report.kept), (2, 0));
    assert!(names(&w).await.is_empty());
}

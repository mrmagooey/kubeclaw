//! The per-task NetworkPolicy sweep (docs/specs/2026-12-24-v2-task-target-scope.md TS38, TS41): the leader runs it from the task tick, at
//! most every 30 s, and once at the first leader tick after process start. It keeps the policies of a root while any task row with that
//! `target_scope_root` runs, deletes the policies of every other root (an ended engagement, a deleted row, a crash), and replaces a
//! policy whose hash no longer matches the scope and the current deny ranges.
//!
//! It never creates a policy. The one exception is the same-named replacement (delete, then create) of an existing policy whose root is
//! still running; a target the current deny ranges no longer allow deletes instead, after the root's warm rows stop (so the next call of
//! the task starts a pod again and is refused at the start check). Pods only ever lose access in the gap: a missing policy leaves a pod with the
//! broker alone.
//!
//! ORDER. The API list is read FIRST, the running roots second. A task starting between the two reads has its row (running) before its
//! policy exists, so a policy that is in the list always belongs to a row the later store read can see; a policy created after the list is
//! never examined. The reverse order would read "no running row" for a root whose first pod starts in between and delete its fresh policy.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use kubeclaw_broker::TargetScope;
use kubeclaw_store::{task as task_store, warm_sandbox};
use uuid::Uuid;

use crate::jobs::k8s::scope_policy::{build, parse_policy_name, PolicySet};
use crate::jobs::{JobRunner, TaskPolicy, TaskPolicyKind, TASK_POLICIES_NOT_AVAILABLE};
use crate::turn::TurnDeps;

/// A process sweeps at most this often.
pub const EVERY: Duration = Duration::from_secs(30);
/// The whole sweep is bounded so a degraded API server cannot stall the tick.
const BUDGET: Duration = Duration::from_secs(25);
/// One pass deletes or replaces at most this many policies; the rest wait for the next pass. Kept policies cost nothing and do not count.
pub const MAX_CHANGES: usize = 100;

/// What one sweep did, for tests and the log.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PolicySweepReport {
    /// Policies deleted: of a root with no running task, or of a root whose scope the deny ranges no longer allow.
    pub deleted: usize,
    /// Policies deleted and created again because their hash differed.
    pub replaced: usize,
    /// Policies left as they were.
    pub kept: usize,
}

/// The task tick's entry: with the gate on, when this process is the leader and due, the sweep runs in its own task (bounded, panics
/// caught), so a slow Kubernetes API never delays the tick. With the gate off nothing runs and no timer is consumed.
pub async fn tick(deps: &Arc<TurnDeps>) {
    if !deps.turn_control.task_network_policies() {
        return;
    }
    // Leader duty: a follower returns before the timer is consumed, so it sweeps at once when it is promoted.
    if !deps.background.singletons().gate().is_leader()
        || !deps.background.scope_policy_sweep_due(EVERY)
    {
        return;
    }
    let deps = deps.clone();
    tokio::spawn(async move {
        // Leadership is verified right before the side effects.
        if !deps.background.singletons().gate().verify().await {
            return;
        }
        let run = std::panic::AssertUnwindSafe(tokio::time::timeout(BUDGET, sweep_once(&deps)))
            .catch_unwind()
            .await;
        match run {
            Ok(Ok(Ok(report))) if report.deleted == 0 && report.replaced == 0 => {}
            Ok(Ok(Ok(report))) => tracing::info!(?report, "task network policy sweep"),
            Ok(Ok(Err(e))) => tracing::error!(error = ?e, "the task network policy sweep failed"),
            Ok(Err(_)) => tracing::warn!(
                "the task network policy sweep ran out of time; it resumes on the next sweep"
            ),
            Err(panic) => tracing::error!(
                panic = %crate::panic_message(&*panic),
                "PANIC in the task network policy sweep -- recovered; it resumes on the next sweep"
            ),
        }
    });
}

/// One unguarded sweep (tests call it directly). Does nothing with the gate off or with a runner that has no policy operations.
pub async fn sweep_once(deps: &Arc<TurnDeps>) -> anyhow::Result<PolicySweepReport> {
    if !deps.turn_control.task_network_policies() {
        return Ok(PolicySweepReport::default());
    }
    sweep_policies(
        deps.jobs.as_ref(),
        &deps.pool,
        deps.turn_control.task_network_policy_deny(),
    )
    .await
}

/// The sweep against a runner and a pool (the gate is the caller's). A list error changes nothing and is returned.
pub(crate) async fn sweep_policies(
    jobs: &dyn JobRunner,
    pool: &sqlx::PgPool,
    deny: &[ipnet::IpNet],
) -> anyhow::Result<PolicySweepReport> {
    // 1. The API list, FIRST (see the module comment).
    let listed = match jobs.task_policies().await {
        Ok(l) => l,
        Err(e) if e.to_string() == TASK_POLICIES_NOT_AVAILABLE => {
            return Ok(PolicySweepReport::default())
        }
        Err(e) => return Err(e),
    };
    // Only objects whose name and task-scope label agree on one root, and whose kind is known, are ours to judge.
    let mine: Vec<(Uuid, TaskPolicy)> = listed
        .into_iter()
        .filter_map(|p| {
            let root = p.root?;
            let named = parse_policy_name(&p.name)?;
            let kind_matches = matches!(
                (named.1, p.kind),
                (false, TaskPolicyKind::Egress) | (true, TaskPolicyKind::Dns)
            );
            (named.0 == root && kind_matches).then_some((root, p))
        })
        .collect();
    let mut roots: Vec<Uuid> = mine.iter().map(|(r, _)| *r).collect();
    roots.sort();
    roots.dedup();
    // 2. The running roots, AFTER the list.
    let running = task_store::roots_with_running_tasks(pool, &roots).await?;

    let mut report = PolicySweepReport::default();
    let mut remaining = mine.len();
    let mut scopes: HashMap<Uuid, Option<TargetScope>> = HashMap::new();
    let mut by_root: BTreeMap<Uuid, Vec<TaskPolicy>> = BTreeMap::new();
    for (root, p) in mine {
        by_root.entry(root).or_default().push(p);
    }
    let mut changes = 0;
    for (root, policies) in by_root {
        for p in policies {
            if changes >= MAX_CHANGES {
                report.kept += 1;
                continue;
            }
            let outcome = if running.contains(&root) {
                judge_running(jobs, pool, deny, &mut scopes, root, &p).await
            } else {
                if delete(jobs, &p.name).await {
                    Change::Deleted
                } else {
                    Change::Kept
                }
            };
            match outcome {
                Change::Kept => report.kept += 1,
                Change::Deleted => {
                    report.deleted += 1;
                    changes += 1;
                    remaining -= 1;
                }
                Change::Replaced => {
                    report.replaced += 1;
                    changes += 1;
                }
            }
        }
    }
    crate::jobs::k8s::set_policies_active(remaining);
    Ok(report)
}

enum Change {
    Kept,
    Deleted,
    Replaced,
}

async fn delete(jobs: &dyn JobRunner, name: &str) -> bool {
    match jobs.task_policy_delete(name).await {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!(policy = name, error = ?e, "deleting a task network policy failed; the next sweep tries again");
            false
        }
    }
}

/// The scope of a running root, read from any running row that carries it (the root's own row or a copy): a root row that ended or was
/// purged while a copy still runs is judged against the current deny ranges all the same. None (nothing running, or unreadable): the
/// policy is kept.
async fn scope_of(pool: &sqlx::PgPool, root: Uuid) -> Option<TargetScope> {
    let value = match task_store::running_scope_of_root(pool, root).await {
        Ok(Some(v)) => v,
        Ok(None) => return None,
        Err(e) => {
            tracing::warn!(%root, error = ?e, "reading the scope of a running root failed; its policy is kept");
            return None;
        }
    };
    TargetScope::parse(&value).ok()
}

/// A policy of a root with a running task: kept when its hash matches the rebuild, replaced when it differs, deleted (and the root's
/// warm rows stopped) when a target is now inside a deny range.
async fn judge_running(
    jobs: &dyn JobRunner,
    pool: &sqlx::PgPool,
    deny: &[ipnet::IpNet],
    scopes: &mut HashMap<Uuid, Option<TargetScope>>,
    root: Uuid,
    p: &TaskPolicy,
) -> Change {
    if let std::collections::hash_map::Entry::Vacant(slot) = scopes.entry(root) {
        slot.insert(scope_of(pool, root).await);
    }
    let Some(scope) = scopes[&root].as_ref() else {
        return Change::Kept;
    };
    let dns = p.kind == TaskPolicyKind::Dns;
    let set = match build(root, scope, deny, dns) {
        Ok(set) => set,
        Err(denied) => {
            tracing::info!(%root, policy = %p.name, %denied, "a target is now inside a deny range; the task network policy is deleted");
            // The warm rows stop BEFORE the delete: if that fails nothing is deleted and the next sweep retries both, so a row never
            // outlives the policy it was admitted under.
            if let Err(e) = warm_sandbox::stop_scope_root(pool, root).await {
                tracing::warn!(%root, error = ?e, "stopping the warm rows of a root whose target is now denied failed; the policy is kept until the next sweep");
                return Change::Kept;
            }
            if !delete(jobs, &p.name).await {
                return Change::Kept;
            }
            return Change::Deleted;
        }
    };
    if p.hash.as_deref() == Some(set.hash.as_str()) {
        return Change::Kept;
    }
    // Only the policy that exists is replaced: the egress policy by its rebuild, the DNS policy by its own (TS36).
    let only = PolicySet {
        egress: if dns { None } else { set.egress },
        dns: if dns { set.dns } else { None },
        hash: set.hash,
    };
    if only.egress.is_none() && only.dns.is_none() {
        return Change::Kept;
    }
    if !delete(jobs, &p.name).await {
        return Change::Kept;
    }
    if let Err(e) = jobs.task_policy_ensure(root, &only).await {
        tracing::warn!(%root, policy = %p.name, error = ?e, "re-creating a task network policy failed; pods of the root have the broker only until the next start ensures it");
    }
    Change::Replaced
}

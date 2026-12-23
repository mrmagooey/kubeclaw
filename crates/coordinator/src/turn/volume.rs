//! Managed volumes in the turn layer (docs/specs/2026-11-26-v2-managed-volumes.md V2, V4-V7, V10, V13-V15): availability and
//! authorization of the `volume:<class>` resources, the per-call acquisition of the principal's and conversation's volumes (row, PVC,
//! lease, heartbeat), the mounts of the call's Job, and the release behind the Job's release barrier.
//!
//! No database lock is held while a call runs: every step is one short statement or transaction (`kubeclaw_store::volume`), and the
//! lease the call holds is renewed by one heartbeat task per row for the call's whole duration, the spawned release included.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use kubeclaw_policy::PolicyEngine;
use kubeclaw_store::volume::{
    self as store, Acquire, CreateError, VolumeClass, VolumeDecl, VolumeRow,
};
use uuid::Uuid;

use super::tools::authorize_volume;
use super::{failure, TurnContext, TurnDeps};
use crate::jobs::{JobRunner, ToolInvocation, VolumeMount, VolumeSpec};

pub const NOT_ENABLED: &str = "managed volumes are not enabled on this install";

/// How long a busy volume is waited for, at most (V7).
const BUSY_WAIT_MAX: Duration = Duration::from_secs(30);
const BUSY_POLL: Duration = Duration::from_millis(250);
/// How long the release barrier may take before the volume is left `busy` for the sweep (V7).
pub const BARRIER_TIMEOUT: Duration = Duration::from_secs(30);
/// Bound on one Kubernetes call of the volume paths (a PVC create, a delete).
pub(crate) const K8S_CALL: Duration = Duration::from_secs(5);
/// Slack on top of the barrier's own timeout before the spawned release gives up on the runner.
const BARRIER_SLACK: Duration = Duration::from_secs(5);
/// Attempts of one declaration (a lost create race, a row that vanished while it was waited for).
const MAX_ATTEMPTS: u32 = 4;

/// V13: managed volumes are usable only when `KUBECLAW_VOLUMES` is on AND the runner may create PVCs.
pub fn available(deps: &TurnDeps) -> bool {
    deps.turn_control.volumes_enabled() && deps.jobs.volume_available()
}

// ---------- the model's view (V15) ----------

/// The per-declaration sentences a sandbox description adds (each with a leading space), by the class's scope.
pub fn sentences(decls: &[VolumeDecl], scopes: &BTreeMap<String, String>) -> String {
    let mut out = String::new();
    for d in decls {
        match scopes.get(&d.class).map(String::as_str) {
            Some("principal") => out.push_str(&format!(
                " Files in {} persist across conversations.",
                d.path
            )),
            Some("conversation") => out.push_str(&format!(
                " Files in {} persist for this conversation.",
                d.path
            )),
            Some("task") => out.push_str(&format!(" Files in {} persist for this task.", d.path)),
            Some("deployment") => out.push_str(&format!(" {} is read-only shared data.", d.path)),
            _ => {}
        }
    }
    out
}

/// The scope of every class the declarations name (a class that no longer exists is absent).
pub async fn scopes_of<'a>(
    pool: &sqlx::PgPool,
    decls: impl Iterator<Item = &'a VolumeDecl>,
) -> anyhow::Result<BTreeMap<String, String>> {
    let names = store::declared_classes(&decls.cloned().collect::<Vec<_>>());
    if names.is_empty() {
        return Ok(BTreeMap::new());
    }
    Ok(store::classes_named(pool, &names)
        .await?
        .into_iter()
        .map(|c| (c.name, c.scope))
        .collect())
}

// ---------- authorization (V5) ----------

/// Whether a declaration of a task class is out of place: there is no scope task (a live turn), so nothing task-scoped is offered.
pub fn hides_task_classes(
    scope_task: Option<Uuid>,
    decls: &[VolumeDecl],
    task_classes: &HashSet<String>,
) -> bool {
    scope_task.is_none() && decls.iter().any(|d| task_classes.contains(&d.class))
}

/// The listing's rule for one tool or sandbox: no volumes, or volumes usable here and `invoke volume:<class>` for every declared class,
/// and no task class outside a background run. `asked` caches the decisions of this listing, so a class shared by several tools is asked
/// (and audited) once. `task_classes` is every task-scoped class, read once per listing. `scope_task` is the task the listed tools will run
/// under (the context's, or the one an admission listing passes for a background run that does not exist yet).
pub async fn listed(
    policy: &dyn PolicyEngine,
    ctx: &TurnContext,
    scope_task: Option<Uuid>,
    decls: &[VolumeDecl],
    usable: bool,
    asked: &mut HashMap<String, bool>,
    task_classes: &HashSet<String>,
) -> anyhow::Result<bool> {
    if decls.is_empty() {
        return Ok(true);
    }
    if !usable || hides_task_classes(scope_task, decls, task_classes) {
        return Ok(false);
    }
    let mut all = true;
    for class in store::declared_classes(decls) {
        let allowed = match asked.get(&class) {
            Some(a) => *a,
            None => {
                let a = authorize_volume(policy, ctx, &class, None).await?;
                asked.insert(class, a);
                a
            }
        };
        all &= allowed;
    }
    Ok(all)
}

/// A refusal before or during a call: the typed code and the model-visible text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub code: failure::FailureCode,
    pub text: String,
}

impl Refusal {
    fn unavailable(text: impl Into<String>) -> Self {
        Refusal {
            code: failure::FailureCode::ToolUnavailable,
            text: text.into(),
        }
    }
    pub(super) fn result(self) -> super::DispatchResult {
        super::DispatchResult::failed(self.code, super::error_result(&self.text))
    }
}

/// The call-time rule (V5, V13): usable here, and `invoke volume:<class>` for every declared class (all asked, so every decision is
/// audited). `Ok(None)` = allowed.
pub async fn check_call(
    deps: &TurnDeps,
    ctx: &TurnContext,
    decls: &[VolumeDecl],
    rationale: Option<&str>,
) -> anyhow::Result<Option<Refusal>> {
    if decls.is_empty() {
        return Ok(None);
    }
    if !available(deps) {
        return Ok(Some(Refusal::unavailable(NOT_ENABLED)));
    }
    let task_classes: HashSet<String> = store::task_class_names(&deps.pool)
        .await?
        .into_iter()
        .collect();
    if hides_task_classes(ctx.scope_task(), decls, &task_classes) {
        return Ok(Some(Refusal::unavailable(super::sandbox::BACKGROUND_ONLY)));
    }
    let mut denied = Vec::new();
    for class in store::declared_classes(decls) {
        if !authorize_volume(deps.policy.as_ref(), ctx, &class, rationale).await? {
            denied.push(class);
        }
    }
    Ok(denied.first().map(|c| Refusal {
        code: failure::FailureCode::NotPermitted,
        text: format!("the volume '{c}' is not permitted for this principal"),
    }))
}

// ---------- the held volumes ----------

/// Renews one row's lease every `lease / 3`. The task reports the class on `lost` and ends when a renewal affects no row: the volume was
/// erased (or its lease lapsed and was returned), and the call is cancelled.
fn spawn_heartbeat(
    pool: sqlx::PgPool,
    id: Uuid,
    class: String,
    owner: Uuid,
    lease: Duration,
    lost: tokio::sync::mpsc::UnboundedSender<String>,
) -> tokio::task::JoinHandle<()> {
    let every = (lease / 3).max(Duration::from_millis(10));
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(every).await;
            match store::heartbeat(&pool, id, owner, lease).await {
                Ok(true) => {}
                Ok(false) => {
                    let _ = lost.send(class);
                    return;
                }
                Err(e) => {
                    tracing::warn!(volume = %id, error = ?e, "renewing a managed volume lease failed")
                }
            }
        }
    })
}

struct HeldRow {
    id: Uuid,
    class: String,
    beat: tokio::task::JoinHandle<()>,
}

/// The managed volumes one call holds, and its mounts. Dropping it (the call ended, failed, timed out or was cancelled) hands the rows to
/// a spawned release (V7): the release barrier, then the lease release; the heartbeats keep running until then. Never blocks the caller.
pub struct Held {
    pool: sqlx::PgPool,
    jobs: Arc<dyn JobRunner>,
    /// This call's own owner token (a fresh id per call, so every conditional statement on a row is exact per call, never per process).
    me: Uuid,
    lease: Duration,
    barrier: Duration,
    rows: Vec<HeldRow>,
    mounts: Vec<VolumeMount>,
    /// The Job's name once the call is about to create it; `None` = no Job was created (a refusal), so there is nothing to wait for.
    job_name: Option<String>,
    lost_tx: tokio::sync::mpsc::UnboundedSender<String>,
    lost_rx: tokio::sync::mpsc::UnboundedReceiver<String>,
}

impl Held {
    fn new(deps: &TurnDeps) -> Held {
        let (lost_tx, lost_rx) = tokio::sync::mpsc::unbounded_channel();
        Held {
            pool: deps.pool.clone(),
            jobs: deps.jobs.clone(),
            me: Uuid::new_v4(),
            lease: deps.background.agent_lease(),
            barrier: deps.turn_control.volume_barrier_timeout(),
            rows: Vec::new(),
            mounts: Vec::new(),
            job_name: None,
            lost_tx,
            lost_rx,
        }
    }

    fn add(&mut self, id: Uuid, class: &str) {
        let beat = spawn_heartbeat(
            self.pool.clone(),
            id,
            class.to_string(),
            self.me,
            self.lease,
            self.lost_tx.clone(),
        );
        self.rows.push(HeldRow {
            id,
            class: class.to_string(),
            beat,
        });
    }

    /// Forgets a row this call no longer holds (a failed create), stopping its heartbeat.
    fn forget(&mut self, id: Uuid) {
        if let Some(i) = self.rows.iter().position(|r| r.id == id) {
            self.rows.remove(i).beat.abort();
        }
    }

    fn highest_id(&self) -> Option<Uuid> {
        self.rows.iter().map(|r| r.id).max()
    }

    /// Runs `fut` (the Job) while the heartbeats watch the rows. `Err(class)`: a heartbeat found its row removed, so `fut` was dropped
    /// (which cancels the Job) and the call fails. A loss already reported wins over a Job that is also ready.
    pub async fn guarded<T>(&mut self, fut: impl Future<Output = T>) -> Result<T, String> {
        if self.rows.is_empty() {
            return Ok(fut.await);
        }
        tokio::select! {
            biased;
            Some(class) = self.lost_rx.recv() => Err(class),
            r = fut => Ok(r),
        }
    }

    pub fn mounts(&self) -> &[VolumeMount] {
        &self.mounts
    }

    /// The owner token of this call's leases (what `Holds::owner` converts).
    pub fn owner(&self) -> Uuid {
        self.me
    }

    /// The ids of the held rows, ascending.
    pub fn ids(&self) -> Vec<Uuid> {
        let mut ids: Vec<Uuid> = self.rows.iter().map(|r| r.id).collect();
        ids.sort();
        ids
    }

    /// The rows now belong to a warm pod's hold: stops the heartbeats and forgets the rows, releasing nothing (the conversion cleared the
    /// lease; the pod's row releases the hold when it is deleted).
    pub fn handed_over(&mut self) {
        for r in self.rows.drain(..) {
            r.beat.abort();
        }
    }

    /// The text of the failure of a call whose volume was removed.
    pub fn removed_text(class: &str) -> String {
        format!("the volume '{class}' was removed during the call")
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        let rows = std::mem::take(&mut self.rows);
        if rows.is_empty() {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            for r in rows {
                r.beat.abort();
            }
            return;
        };
        let (pool, jobs, me, barrier) =
            (self.pool.clone(), self.jobs.clone(), self.me, self.barrier);
        let job = self.job_name.take();
        handle.spawn(async move {
            let ids: Vec<Uuid> = rows.iter().map(|r| r.id).collect();
            let clear = match &job {
                // No Job was created: nothing can still be using the volumes.
                None => true,
                // The runner bounds the barrier itself; this outer bound only guards a runner that does not answer at all.
                Some(name) => match tokio::time::timeout(
                    barrier + BARRIER_SLACK,
                    jobs.volume_release_barrier(name, &ids, barrier),
                )
                .await
                {
                    Ok(Ok(clear)) => clear,
                    Ok(Err(e)) => {
                        tracing::warn!(job = %name, error = ?e, "the volume release barrier failed: the volumes stay busy until their leases lapse");
                        false
                    }
                    Err(_) => {
                        tracing::warn!(job = %name, "the volume release barrier did not answer: the volumes stay busy until their leases lapse");
                        false
                    }
                },
            };
            if clear {
                // The heartbeats covered the barrier; each one stops just before its own row is released.
                for r in &rows {
                    r.beat.abort();
                    match store::release(&pool, r.id, me).await {
                        Ok(true) => {}
                        Ok(false) => tracing::info!(volume = %r.id, class = %r.class, "a managed volume was erased or reclaimed before its call finished"),
                        Err(e) => tracing::warn!(volume = %r.id, error = ?e, "releasing a managed volume failed: the lease lapses and the sweep recovers it"),
                    }
                }
            } else {
                tracing::warn!(job = ?job, "a Job's pods still held its managed volumes after the release barrier: they stay busy until their leases lapse");
                for r in &rows {
                    r.beat.abort();
                }
            }
        });
    }
}

// ---------- acquisition (V6-V8) ----------

/// Resolves a call's declarations to mounts, taking the leases of its managed volumes (creating rows and PVCs on first use), and sets
/// `inv.mounts` and `inv.job_id` (a fresh id per call, which names the Job the release barrier waits for). `tool_name` is the name the
/// Job is created under. `None` = the call declares no volumes (nothing is changed).
pub async fn prepare(
    deps: &TurnDeps,
    ctx: &TurnContext,
    decls: &[VolumeDecl],
    tool_name: &str,
    inv: &mut ToolInvocation,
    call_timeout: Duration,
) -> Result<Option<Held>, Refusal> {
    if decls.is_empty() {
        return Ok(None);
    }
    let deadline = Instant::now() + BUSY_WAIT_MAX.min(call_timeout);
    let mut held = match acquire(deps, ctx, decls, deadline, false).await {
        Ok(held) => held,
        Err(PodVolumeStop::Refused(refusal)) => return Err(refusal),
        // Only a call that asks for a pod's volumes is told who holds one.
        Err(PodVolumeStop::HeldBy(_, class)) => return Err(busy_refusal(&class)),
    };
    // One renewal on every held row right before the Job: a volume erased since it was taken is refused here, before anything is created.
    for r in &held.rows {
        match store::heartbeat(&deps.pool, r.id, held.me, held.lease).await {
            Ok(true) => {}
            Ok(false) => return Err(being_deleted(&r.class)),
            Err(e) => return Err(db_refusal(e, &r.class)),
        }
    }
    let job_id = Uuid::new_v4();
    inv.mounts = held.mounts.clone();
    inv.job_id = Some(job_id);
    held.job_name = Some(crate::jobs::k8s::tool_job_name(
        tool_name,
        &inv.turn_id,
        job_id,
    ));
    Ok(Some(held))
}

/// What stopped the acquisition of a pod's volumes.
#[derive(Debug)]
pub enum PodVolumeStop {
    Refused(Refusal),
    /// A warm pod (its row id) holds the volume of this class: the caller decides (reap it, share its pod, or refuse).
    HeldBy(Uuid, String),
}

impl From<Refusal> for PodVolumeStop {
    fn from(r: Refusal) -> Self {
        PodVolumeStop::Refused(r)
    }
}

/// The volumes a starting warm pod takes: each under this call's lease (the pod's start converts them into holds), and their mounts in
/// declaration order. Deployment mounts are read-only with no volume id.
pub struct PodVolumes {
    pub held: Held,
    pub mounts: Vec<VolumeMount>,
}

/// The acquisition of a task pod's volumes (`decls` are task and deployment classes only; any other scope fails closed, since a class
/// can be re-scoped while it has no instances). A volume a warm pod already holds is `HeldBy`, never waited for here; a volume leased
/// by a call is waited for until `deadline`.
pub(super) async fn prepare_for_pod(
    deps: &TurnDeps,
    ctx: &TurnContext,
    decls: &[VolumeDecl],
    deadline: Instant,
) -> Result<PodVolumes, PodVolumeStop> {
    let mut held = acquire(deps, ctx, decls, deadline, true).await?;
    let mounts = std::mem::take(&mut held.mounts);
    Ok(PodVolumes { held, mounts })
}

/// A pod mounts task and deployment volumes only.
fn pod_scope_refusal(class: &VolumeClass) -> Result<(), Refusal> {
    match class.scope.as_str() {
        "task" | "deployment" => Ok(()),
        _ => Err(Refusal::unavailable(
            crate::task::background_text::TOOL_COULD_NOT_BE_RUN,
        )),
    }
}

/// The warm row that holds the volume, if any (a failed read counts as none: the caller polls again).
async fn holder_of(deps: &TurnDeps, id: Uuid) -> Option<Uuid> {
    match store::get_instance(&deps.pool, id).await {
        Ok(row) => row.and_then(|r| r.holder_warm_id),
        Err(e) => {
            tracing::warn!(volume = %id, error = ?e, "reading a busy managed volume failed");
            None
        }
    }
}

/// How far apart the two zero answers of [`volumes_clear`] are.
pub(crate) const CLEAR_GAP: Duration = Duration::from_secs(1);

/// Whether no pod mounts any of `ids`: `pods_with_volume` answers 0 for every id, twice, at least [`CLEAR_GAP`] apart (a pod that is
/// terminating still counts, and a ReadWriteOnce volume must not be attached to a second node meanwhile). A failed or slow answer is
/// "not clear"; the caller retries later. Shared by every path that releases a hold.
pub(crate) async fn volumes_clear(jobs: &dyn JobRunner, ids: &[Uuid]) -> bool {
    if ids.is_empty() {
        return true;
    }
    for round in 0..2 {
        if round > 0 {
            tokio::time::sleep(CLEAR_GAP).await;
        }
        for id in ids {
            match tokio::time::timeout(K8S_CALL, jobs.pods_with_volume(*id)).await {
                Ok(Ok(0)) => {}
                Ok(Ok(_)) => return false,
                Ok(Err(e)) => {
                    tracing::warn!(volume = %id, error = ?e, "counting the pods of a managed volume failed");
                    return false;
                }
                Err(_) => return false,
            }
        }
    }
    true
}

/// A store failure while acquiring: logged, and the model sees which volume (never the cause).
fn db_refusal(e: impl std::fmt::Debug, class: &str) -> Refusal {
    tracing::error!(error = ?e, class = %class, "a managed volume store call failed");
    Refusal::unavailable(format!("the volume '{class}' is unavailable; try again"))
}

fn busy_refusal(class: &str) -> Refusal {
    Refusal::unavailable(format!("the volume '{class}' is busy; try again"))
}

/// The `(conversation, task)` key of the row a class has in this context: a principal class has neither, a conversation class the
/// conversation, a task class both (a task class is only reached with a scope task: `scope_refusal`).
fn row_key(ctx: &TurnContext, scope: &str) -> (Option<Uuid>, Option<Uuid>) {
    match scope {
        "conversation" => (Some(ctx.conversation.0), None),
        "task" => (Some(ctx.conversation.0), ctx.scope_task()),
        _ => (None, None),
    }
}

/// The per-call rules of a class's scope: a conversation class needs a conversation; a task class needs a background run with a scope
/// task that is still running (`available only in background runs`, then the conversation, then `the task has ended`).
async fn scope_refusal(
    deps: &TurnDeps,
    ctx: &TurnContext,
    class: &VolumeClass,
) -> Result<(), Refusal> {
    let needs_conversation =
        || Refusal::unavailable(format!("the volume '{}' needs a conversation", class.name));
    match class.scope.as_str() {
        "conversation" if ctx.conversation.0.is_nil() => Err(needs_conversation()),
        "task" => {
            let Some(task) = ctx.scope_task() else {
                return Err(Refusal::unavailable(super::sandbox::BACKGROUND_ONLY));
            };
            if ctx.conversation.0.is_nil() {
                return Err(needs_conversation());
            }
            match store::task_running(&deps.pool, task).await {
                Ok(true) => Ok(()),
                Ok(false) => Err(Refusal::unavailable("the task has ended")),
                Err(e) => Err(db_refusal(e, &class.name)),
            }
        }
        _ => Ok(()),
    }
}

fn being_deleted(class: &str) -> Refusal {
    Refusal::unavailable(format!("the volume '{class}' is being deleted"))
}

/// Rounds of the whole acquisition: a round that had to back off (below) starts over.
const MAX_ROUNDS: u32 = 6;
/// The pause before a backed-off round starts over.
const BACKOFF: Duration = Duration::from_millis(40);

async fn acquire(
    deps: &TurnDeps,
    ctx: &TurnContext,
    decls: &[VolumeDecl],
    deadline: Instant,
    pod: bool,
) -> Result<Held, PodVolumeStop> {
    if !available(deps) {
        return Err(Refusal::unavailable(NOT_ENABLED).into());
    }
    let names = store::declared_classes(decls);
    if names.len() != decls.len() {
        // The admin route refuses distinct-class violations; a hand-edited row fails closed.
        return Err(
            Refusal::unavailable(crate::task::background_text::TOOL_COULD_NOT_BE_RUN).into(),
        );
    }
    let classes: HashMap<String, VolumeClass> = store::classes_named(&deps.pool, &names)
        .await
        .map_err(|e| db_refusal(e, &names[0]))?
        .into_iter()
        .map(|c| (c.name.clone(), c))
        .collect();
    let principal = ctx.principal.0;
    for d in decls {
        let Some(class) = classes.get(&d.class) else {
            return Err(
                Refusal::unavailable(format!("the volume '{}' no longer exists", d.class)).into(),
            );
        };
        if pod {
            pod_scope_refusal(class)?;
        }
        scope_refusal(deps, ctx, class).await?;
    }

    let mut taken: HashMap<usize, VolumeRow> = HashMap::new();
    let mut held = Held::new(deps);
    'rounds: for round in 0..MAX_ROUNDS {
        // Existing rows first, in ascending id order, then the declarations that have none yet. Taking in ascending order means a call
        // that waits for a row holds only lower ids; the one case that can still break the order (a row that appeared after this lookup)
        // is handled by backing off below, so two calls never wait on each other in a cycle.
        let mut order: Vec<(usize, Option<VolumeRow>)> = Vec::new();
        for (i, d) in decls.iter().enumerate() {
            let class = &classes[&d.class];
            if class.scope == "deployment" {
                continue;
            }
            let (key, task) = row_key(ctx, &class.scope);
            let existing = store::get_instance_for(&deps.pool, &d.class, principal, key, task)
                .await
                .map_err(|e| db_refusal(e, &d.class))?;
            order.push((i, existing));
        }
        order.sort_by_key(|(i, r)| (r.is_none(), r.as_ref().map(|r| r.id), *i));
        for (i, first) in order {
            let class = &classes[&decls[i].class];
            match take(deps, ctx, &mut held, class, first, deadline, pod).await? {
                Taken::Row(row) => {
                    taken.insert(i, row);
                }
                Taken::HeldBy(warm_id) => {
                    return Err(PodVolumeStop::HeldBy(warm_id, class.name.clone()));
                }
                Taken::BackOff => {
                    // Release what this call holds (no Job exists, so no barrier), pause, and start over with a fresh order.
                    tracing::debug!(class = %class.name, round, "a managed volume call backs off to keep the acquisition order");
                    held = Held::new(deps);
                    taken.clear();
                    let left = deadline.saturating_duration_since(Instant::now());
                    tokio::time::sleep(BACKOFF.min(left)).await;
                    continue 'rounds;
                }
            }
        }
        for (i, d) in decls.iter().enumerate() {
            let class = &classes[&d.class];
            if class.scope == "deployment" {
                let Some(claim) = &class.claim else {
                    return Err(Refusal::unavailable(format!(
                        "the volume '{}' has no claim",
                        d.class
                    ))
                    .into());
                };
                held.mounts.push(VolumeMount {
                    claim: claim.clone(),
                    path: d.path.clone(),
                    read_only: true,
                    volume_id: None,
                });
            } else {
                let row = &taken[&i];
                held.mounts.push(VolumeMount {
                    claim: row.pvc_name.clone(),
                    path: d.path.clone(),
                    read_only: d.read_only.unwrap_or(false),
                    volume_id: Some(row.id),
                });
            }
        }
        return Ok(held);
    }
    record_busy(&names[0]);
    Err(busy_refusal(&names[0]).into())
}

enum Taken {
    Row(VolumeRow),
    /// Waiting would break the ascending-id order while this call holds a higher id: release, back off and start over.
    BackOff,
    /// A warm pod (this row id) holds the volume for its life; only a pod's own acquisition (`pod`) is told.
    HeldBy(Uuid),
}

/// Takes the lease of the scope's volume for this call: an existing `ready` row is acquired, a busy one waited for, a missing one created
/// (cap-checked row, then the PVC, then confirmed). The row is added to `held` (heartbeat running) as soon as the call owns it. `first` is
/// the row the ordering pass already looked up.
async fn take(
    deps: &TurnDeps,
    ctx: &TurnContext,
    held: &mut Held,
    class: &VolumeClass,
    first: Option<VolumeRow>,
    deadline: Instant,
    pod: bool,
) -> Result<Taken, Refusal> {
    let principal = ctx.principal.0;
    let key = row_key(ctx, &class.scope);
    let (me, lease) = (held.me, held.lease);
    let mut first = Some(first);
    let mut attempts = 0u32;
    // Only the paths that change the picture without waiting (a lost create race, a row that vanished) count as attempts; a busy volume
    // is waited for until the shared deadline, however many queued calls it passes through.
    let mut lost = || {
        attempts += 1;
        attempts > MAX_ATTEMPTS
    };
    loop {
        let looked_up = match first.take() {
            Some(row) => row,
            None => store::get_instance_for(&deps.pool, &class.name, principal, key.0, key.1)
                .await
                .map_err(|e| db_refusal(e, &class.name))?,
        };
        let Some(existing) = looked_up else {
            match create(deps, held, class, principal, key, me, lease).await? {
                Some(row) => return Ok(Taken::Row(row)),
                None => {
                    if lost() {
                        record_busy(&class.name);
                        return Err(busy_refusal(&class.name));
                    }
                    continue;
                }
            }
        };
        match store::acquire(&deps.pool, existing.id, me, lease)
            .await
            .map_err(|e| db_refusal(e, &class.name))?
        {
            Acquire::Acquired(row) => {
                held.add(row.id, &class.name);
                return Ok(Taken::Row(row));
            }
            Acquire::Erasing => return Err(being_deleted(&class.name)),
            Acquire::None => {
                if lost() {
                    record_busy(&class.name);
                    return Err(busy_refusal(&class.name));
                }
                continue;
            }
            Acquire::Busy => {
                if pod {
                    if let Some(warm) = holder_of(deps, existing.id).await {
                        return Ok(Taken::HeldBy(warm));
                    }
                }
                if held.highest_id().is_some_and(|h| existing.id < h) {
                    return Ok(Taken::BackOff);
                }
                loop {
                    match store::get_instance(&deps.pool, existing.id).await {
                        Ok(Some(r)) if r.state == "ready" => break,
                        Ok(Some(r)) if pod && r.holder_warm_id.is_some() => {
                            return Ok(Taken::HeldBy(r.holder_warm_id.unwrap_or_default()))
                        }
                        Ok(Some(r)) if r.state == "erasing" => {
                            return Err(being_deleted(&class.name))
                        }
                        Ok(None) => {
                            if lost() {
                                record_busy(&class.name);
                                return Err(busy_refusal(&class.name));
                            }
                            break;
                        }
                        Ok(Some(_)) => {}
                        Err(e) => {
                            tracing::warn!(volume = %existing.id, error = ?e, "polling a busy managed volume failed")
                        }
                    }
                    let now = Instant::now();
                    if now >= deadline {
                        record_busy(&class.name);
                        return Err(busy_refusal(&class.name));
                    }
                    tokio::time::sleep(BUSY_POLL.min(deadline - now)).await;
                }
            }
        }
    }
}

/// First use: the cap-checked row (created `busy`, owned by this call), then the PVC, then the confirmation. `Ok(None)`: a concurrent
/// create won; look the row up again.
async fn create(
    deps: &TurnDeps,
    held: &mut Held,
    class: &VolumeClass,
    principal: Uuid,
    key: (Option<Uuid>, Option<Uuid>),
    me: Uuid,
    lease: Duration,
) -> Result<Option<VolumeRow>, Refusal> {
    let id = Uuid::new_v4();
    let caps = deps.turn_control.volume_caps();
    let row = match store::create_instance(
        &deps.pool,
        id,
        &class.name,
        principal,
        key.0,
        key.1,
        caps,
        me,
        lease,
    )
    .await
    {
        Ok(r) => r,
        Err(CreateError::CapExceeded(k)) => {
            return Err(Refusal {
                code: failure::FailureCode::QuotaExceeded,
                text: format!("your storage quota is full: {}", k.reason()),
            });
        }
        Err(CreateError::Exists) => return Ok(None),
        Err(CreateError::Gone) => return Err(Refusal::unavailable(super::warm::CONVERSATION_GONE)),
        Err(CreateError::TaskEnded) => return Err(Refusal::unavailable("the task has ended")),
        Err(CreateError::UnknownClass) => {
            return Err(Refusal::unavailable(format!(
                "the volume '{}' no longer exists",
                class.name
            )))
        }
        Err(CreateError::BadScope) => {
            return Err(Refusal::unavailable(
                crate::task::background_text::TOOL_COULD_NOT_BE_RUN,
            ))
        }
        Err(CreateError::Busy) => return Err(busy_refusal(&class.name)),
        Err(CreateError::Db(e)) => return Err(db_refusal(e, &class.name)),
    };
    // The row is busy and owned by this call from here: its lease needs the heartbeat while the PVC is created.
    held.add(row.id, &class.name);
    let spec = VolumeSpec {
        pvc_name: row.pvc_name.clone(),
        volume_id: row.id,
        class: class.name.clone(),
        size_mib: u32::try_from(row.size_mib).unwrap_or(0),
        storage_class: class.storage_class.clone(),
    };
    let created = match tokio::time::timeout(K8S_CALL, deps.jobs.volume_create(&spec)).await {
        Ok(Ok(())) => true,
        Ok(Err(e)) => {
            tracing::warn!(volume = %row.id, class = %class.name, error = ?e, "creating a managed volume PVC failed");
            false
        }
        Err(_) => {
            tracing::warn!(volume = %row.id, class = %class.name, "creating a managed volume PVC timed out");
            false
        }
    };
    if !created {
        // The PVC may exist half-made: the sweep deletes by name.
        held.forget(row.id);
        if let Err(e) = store::abandon(&deps.pool, row.id, me).await {
            tracing::warn!(volume = %row.id, error = ?e, "abandoning a managed volume row failed (the lease lapses and the sweep deletes it)");
        }
        return Err(Refusal::unavailable(format!(
            "the volume '{}' could not be created",
            class.name
        )));
    }
    // One retry: the PVC exists, and an unconfirmed row would be erased by the sweep once its lease lapsed.
    let mut confirmed = store::mark_provisioned(&deps.pool, row.id, me).await;
    if confirmed.is_err() {
        confirmed = store::mark_provisioned(&deps.pool, row.id, me).await;
    }
    match confirmed {
        Ok(true) => {}
        Ok(false) => {
            held.forget(row.id);
            return Err(being_deleted(&class.name));
        }
        Err(e) => {
            held.forget(row.id);
            return Err(db_refusal(e, &class.name));
        }
    }
    record_created(&class.name);
    Ok(Some(row))
}

// ---------- erase (V10) ----------

/// After an erase transaction committed: deletes the PVCs of the volumes it marked `erasing`, concurrently. Best effort (5 s each): a
/// failure is logged and the sweep (which deletes the PVC of every `erasing` row) retries.
pub async fn delete_pvcs(jobs: &dyn JobRunner, names: &[String]) {
    if names.is_empty() || !jobs.volume_available() {
        return;
    }
    futures::future::join_all(names.iter().map(|name| async move {
        match tokio::time::timeout(K8S_CALL, jobs.volume_delete(name)).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                tracing::warn!(pvc = %name, error = ?e, "deleting an erased managed volume PVC failed (the sweep retries)")
            }
            Err(_) => {
                tracing::warn!(pvc = %name, "deleting an erased managed volume PVC timed out (the sweep retries)")
            }
        }
    }))
    .await;
}

pub use super::volume_metrics::{
    active, busy, created, delete_failures, deleted, orphan_sweep_held, record_busy,
    record_created, record_delete_failure, record_deleted, render, set_active,
    set_orphan_sweep_held,
};

#[cfg(test)]
mod tests {
    use super::*;

    fn decl(class: &str, path: &str) -> VolumeDecl {
        VolumeDecl {
            class: class.into(),
            path: path.into(),
            read_only: None,
        }
    }

    #[test]
    fn listed_hides_task_classes_without_a_scope_task() {
        let tasks: HashSet<String> = ["wk".to_string()].into();
        let (with, without) = (vec![decl("wk", "/data")], vec![decl("other", "/data")]);
        assert!(hides_task_classes(None, &with, &tasks));
        assert!(
            !hides_task_classes(Some(Uuid::new_v4()), &with, &tasks),
            "a background run sees it"
        );
        assert!(
            !hides_task_classes(None, &without, &tasks),
            "other classes are untouched"
        );
        assert!(!hides_task_classes(None, &[], &tasks));
    }

    #[test]
    fn the_task_sentence_says_for_this_task() {
        let scopes: BTreeMap<String, String> = [("wk".to_string(), "task".to_string())].into();
        assert_eq!(
            sentences(&[decl("wk", "/data")], &scopes),
            " Files in /data persist for this task."
        );
    }
}

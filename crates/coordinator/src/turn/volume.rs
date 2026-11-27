//! Managed volumes in the turn layer (docs/specs/2026-11-26-v2-managed-volumes.md V2, V4-V7, V10, V13-V15): availability and
//! authorization of the `volume:<class>` resources, the per-call acquisition of the principal's and conversation's volumes (row, PVC,
//! lease, heartbeat), the mounts of the call's Job, and the release behind the Job's release barrier.
//!
//! No database lock is held while a call runs: every step is one short statement or transaction (`kubeclaw_store::volume`), and the
//! lease the call holds is renewed by one heartbeat task per row for the call's whole duration, the spawned release included.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::sync::{Arc, Mutex};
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

/// The listing's rule for one tool or sandbox: no volumes, or volumes usable here and `invoke volume:<class>` for every declared class.
/// `asked` caches the decisions of this listing, so a class shared by several tools is asked (and audited) once.
pub async fn listed(
    policy: &dyn PolicyEngine,
    ctx: &TurnContext,
    decls: &[VolumeDecl],
    usable: bool,
    asked: &mut HashMap<String, bool>,
) -> anyhow::Result<bool> {
    if decls.is_empty() {
        return Ok(true);
    }
    if !usable {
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
            me: deps.background.instance_id(),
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

    /// Runs `fut` (the Job) while the heartbeats watch the rows. `Err(class)`: a heartbeat found its row removed, so `fut` was dropped
    /// (which cancels the Job) and the call fails.
    pub async fn guarded<T>(&mut self, fut: impl Future<Output = T>) -> Result<T, String> {
        if self.rows.is_empty() {
            return Ok(fut.await);
        }
        tokio::select! {
            r = fut => Ok(r),
            Some(class) = self.lost_rx.recv() => Err(class),
        }
    }

    pub fn mounts(&self) -> &[VolumeMount] {
        &self.mounts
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
                Some(name) => match jobs.volume_release_barrier(name, &ids, barrier).await {
                    Ok(clear) => clear,
                    Err(e) => {
                        tracing::warn!(job = %name, error = ?e, "the volume release barrier failed: the volumes stay busy until their leases lapse");
                        false
                    }
                },
            };
            if clear {
                for r in &rows {
                    match store::release(&pool, r.id, me).await {
                        Ok(true) => {}
                        Ok(false) => tracing::info!(volume = %r.id, class = %r.class, "a managed volume was erased or reclaimed before its call finished"),
                        Err(e) => tracing::warn!(volume = %r.id, error = ?e, "releasing a managed volume failed: the lease lapses and the sweep recovers it"),
                    }
                }
            } else {
                tracing::warn!(job = ?job, "a Job's pods still held its managed volumes after the release barrier: they stay busy until their leases lapse");
            }
            // Only now do the heartbeats stop: they covered the barrier too.
            for r in rows {
                r.beat.abort();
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
    let mut held = acquire(deps, ctx, decls, call_timeout).await?;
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

async fn acquire(
    deps: &TurnDeps,
    ctx: &TurnContext,
    decls: &[VolumeDecl],
    call_timeout: Duration,
) -> Result<Held, Refusal> {
    if !available(deps) {
        return Err(Refusal::unavailable(NOT_ENABLED));
    }
    let db = |e: anyhow::Error| {
        tracing::error!(error = ?e, "a managed volume store call failed");
        Refusal::unavailable(crate::task::background_text::TOOL_COULD_NOT_BE_RUN)
    };
    let names = store::declared_classes(decls);
    let classes: HashMap<String, VolumeClass> = store::classes_named(&deps.pool, &names)
        .await
        .map_err(db)?
        .into_iter()
        .map(|c| (c.name.clone(), c))
        .collect();
    let (principal, conversation) = (ctx.principal.0, ctx.conversation.0);
    for d in decls {
        let Some(class) = classes.get(&d.class) else {
            return Err(Refusal::unavailable(format!(
                "the volume '{}' no longer exists",
                d.class
            )));
        };
        if class.scope == "conversation" && conversation.is_nil() {
            return Err(Refusal::unavailable(format!(
                "the volume '{}' needs a conversation",
                d.class
            )));
        }
    }

    // Existing rows first, in ascending id order (the order two calls on the same volumes take them in, so they cannot wait on each other
    // in a cycle), then the declarations that have none yet.
    let mut order: Vec<(usize, Option<Uuid>)> = Vec::new();
    for (i, d) in decls.iter().enumerate() {
        let class = &classes[&d.class];
        if class.scope == "deployment" {
            continue;
        }
        let key = (class.scope == "conversation").then_some(conversation);
        let existing = store::get_instance_for(&deps.pool, &d.class, principal, key)
            .await
            .map_err(db)?;
        order.push((i, existing.map(|r| r.id)));
    }
    order.sort_by_key(|(i, id)| (id.is_none(), *id, *i));

    let mut held = Held::new(deps);
    let wait = BUSY_WAIT_MAX.min(call_timeout);
    let mut taken: HashMap<usize, VolumeRow> = HashMap::new();
    for (i, _) in order {
        let d = &decls[i];
        let class = &classes[&d.class];
        let row = take(deps, ctx, &mut held, class, wait).await?;
        taken.insert(i, row);
    }

    for (i, d) in decls.iter().enumerate() {
        let class = &classes[&d.class];
        if class.scope == "deployment" {
            let Some(claim) = &class.claim else {
                return Err(Refusal::unavailable(format!(
                    "the volume '{}' has no claim",
                    d.class
                )));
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
    Ok(held)
}

/// Takes the lease of the scope's volume for this call: an existing `ready` row is acquired, a busy one waited for, a missing one created
/// (cap-checked row, then the PVC, then confirmed). The row is added to `held` (heartbeat running) as soon as the call owns it.
async fn take(
    deps: &TurnDeps,
    ctx: &TurnContext,
    held: &mut Held,
    class: &VolumeClass,
    wait: Duration,
) -> Result<VolumeRow, Refusal> {
    let db = |e: anyhow::Error| {
        tracing::error!(error = ?e, class = %class.name, "a managed volume store call failed");
        Refusal::unavailable(crate::task::background_text::TOOL_COULD_NOT_BE_RUN)
    };
    let (principal, conversation) = (ctx.principal.0, ctx.conversation.0);
    let key = (class.scope == "conversation").then_some(conversation);
    let (me, lease) = (held.me, held.lease);
    let being_deleted =
        || Refusal::unavailable(format!("the volume '{}' is being deleted", class.name));
    let mut attempts = 0u32;
    loop {
        attempts += 1;
        if attempts > MAX_ATTEMPTS {
            return Err(Refusal::unavailable(format!(
                "the volume '{}' is busy; try again",
                class.name
            )));
        }
        let Some(existing) = store::get_instance_for(&deps.pool, &class.name, principal, key)
            .await
            .map_err(db)?
        else {
            match create(deps, held, class, principal, key, me, lease).await? {
                Some(row) => return Ok(row),
                None => continue,
            }
        };
        match store::acquire(&deps.pool, existing.id, me, lease)
            .await
            .map_err(db)?
        {
            Acquire::Acquired(row) => {
                held.add(row.id, &class.name);
                return Ok(row);
            }
            Acquire::Erasing => return Err(being_deleted()),
            Acquire::None => continue,
            Acquire::Busy => {
                let deadline = Instant::now() + wait;
                loop {
                    match store::get_instance(&deps.pool, existing.id).await {
                        Ok(Some(r)) if r.state == "ready" => break,
                        Ok(Some(r)) if r.state == "erasing" => return Err(being_deleted()),
                        Ok(None) => break,
                        Ok(Some(_)) => {}
                        Err(e) => {
                            tracing::warn!(volume = %existing.id, error = ?e, "polling a busy managed volume failed")
                        }
                    }
                    let now = Instant::now();
                    if now >= deadline {
                        record_busy(&class.name);
                        return Err(Refusal::unavailable(format!(
                            "the volume '{}' is busy; try again",
                            class.name
                        )));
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
    key: Option<Uuid>,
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
        key,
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
        Err(CreateError::Db(e)) => {
            tracing::error!(error = ?e, class = %class.name, "creating a managed volume row failed");
            return Err(Refusal::unavailable(
                crate::task::background_text::TOOL_COULD_NOT_BE_RUN,
            ));
        }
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
    match store::mark_provisioned(&deps.pool, row.id, me).await {
        Ok(true) => {}
        Ok(false) => {
            held.forget(row.id);
            return Err(Refusal::unavailable(format!(
                "the volume '{}' is being deleted",
                class.name
            )));
        }
        Err(e) => {
            tracing::error!(volume = %row.id, error = ?e, "confirming a managed volume failed");
            held.forget(row.id);
            return Err(Refusal::unavailable(
                crate::task::background_text::TOOL_COULD_NOT_BE_RUN,
            ));
        }
    }
    record_created(&class.name);
    Ok(Some(row))
}

// ---------- erase (V10) ----------

/// After an erase transaction committed: deletes the PVCs of the volumes it marked `erasing`. Best effort (5 s each): a failure is logged
/// and the sweep (which deletes the PVC of every `erasing` row) retries.
pub async fn delete_pvcs(jobs: &dyn JobRunner, names: &[String]) {
    if names.is_empty() || !jobs.volume_available() {
        return;
    }
    for name in names {
        match tokio::time::timeout(K8S_CALL, jobs.volume_delete(name)).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                tracing::warn!(pvc = %name, error = ?e, "deleting an erased managed volume PVC failed (the sweep retries)")
            }
            Err(_) => {
                tracing::warn!(pvc = %name, "deleting an erased managed volume PVC timed out (the sweep retries)")
            }
        }
    }
}

// ---------- metrics (V14) ----------

static CREATED: Mutex<BTreeMap<String, u64>> = Mutex::new(BTreeMap::new());
static DELETED: Mutex<BTreeMap<(String, &'static str), u64>> = Mutex::new(BTreeMap::new());
static BUSY: Mutex<BTreeMap<String, u64>> = Mutex::new(BTreeMap::new());
static DELETE_FAILURES: Mutex<BTreeMap<String, u64>> = Mutex::new(BTreeMap::new());
static ACTIVE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The `reason` label values of `kubeclaw_volume_deleted_total`; anything else (`unprovisioned`, `create_failed`) counts as `other`.
const DELETE_REASONS: [&str; 4] = ["idle", "erased", "operator", "orphan"];

fn bump<K: Ord>(m: &Mutex<BTreeMap<K, u64>>, k: K) {
    *m.lock()
        .unwrap_or_else(|p| p.into_inner())
        .entry(k)
        .or_insert(0) += 1;
}

fn get<K: Ord + Clone>(m: &Mutex<BTreeMap<K, u64>>, k: &K) -> u64 {
    m.lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(k)
        .copied()
        .unwrap_or(0)
}

/// `kubeclaw_volume_created_total{class}`: a PVC was created and confirmed.
pub fn record_created(class: &str) {
    bump(&CREATED, class.to_string());
}

/// `kubeclaw_volume_deleted_total{class,reason}`: a row was removed after its PVC was confirmed gone.
pub fn record_deleted(class: &str, reason: &str) {
    let reason = DELETE_REASONS
        .iter()
        .find(|r| **r == reason)
        .copied()
        .unwrap_or("other");
    bump(&DELETED, (class.to_string(), reason));
}

/// `kubeclaw_volume_busy_total{class}`: a call gave up waiting for a busy volume.
pub fn record_busy(class: &str) {
    bump(&BUSY, class.to_string());
}

/// `kubeclaw_volume_delete_failures_total{class}`: a PVC delete of the sweep failed.
pub fn record_delete_failure(class: &str) {
    bump(&DELETE_FAILURES, class.to_string());
}

/// `kubeclaw_volume_active`: the live (non-erasing) rows the last sweep saw.
pub fn set_active(n: u64) {
    ACTIVE.store(n, std::sync::atomic::Ordering::SeqCst);
}

pub fn created(class: &str) -> u64 {
    get(&CREATED, &class.to_string())
}

pub fn deleted(class: &str, reason: &str) -> u64 {
    DELETED
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .filter(|((c, r), _)| c == class && *r == reason)
        .map(|(_, n)| *n)
        .sum()
}

pub fn busy(class: &str) -> u64 {
    get(&BUSY, &class.to_string())
}

pub fn delete_failures(class: &str) -> u64 {
    get(&DELETE_FAILURES, &class.to_string())
}

pub fn active() -> u64 {
    ACTIVE.load(std::sync::atomic::Ordering::SeqCst)
}

/// The Prometheus text exposition of the managed volume families.
pub fn render() -> String {
    use super::agent::run_metrics::escape_label_value as esc;
    fn family(out: &mut String, name: &str, help: &str, kind: &str) {
        out.push_str(&format!("# HELP {name} {help}\n# TYPE {name} {kind}\n"));
    }
    let mut out = String::new();
    family(
        &mut out,
        "kubeclaw_volume_created_total",
        "Managed volumes created (PVC created and confirmed), by class.",
        "counter",
    );
    for (class, n) in CREATED.lock().unwrap_or_else(|p| p.into_inner()).iter() {
        out.push_str(&format!(
            "kubeclaw_volume_created_total{{class=\"{}\"}} {n}\n",
            esc(class)
        ));
    }
    family(&mut out, "kubeclaw_volume_deleted_total", "Managed volumes removed after their PVC was gone, by class and reason (idle, erased, operator, orphan, other).", "counter");
    for ((class, reason), n) in DELETED.lock().unwrap_or_else(|p| p.into_inner()).iter() {
        out.push_str(&format!(
            "kubeclaw_volume_deleted_total{{class=\"{}\",reason=\"{reason}\"}} {n}\n",
            esc(class)
        ));
    }
    family(
        &mut out,
        "kubeclaw_volume_busy_total",
        "Calls that gave up waiting for a busy managed volume, by class.",
        "counter",
    );
    for (class, n) in BUSY.lock().unwrap_or_else(|p| p.into_inner()).iter() {
        out.push_str(&format!(
            "kubeclaw_volume_busy_total{{class=\"{}\"}} {n}\n",
            esc(class)
        ));
    }
    family(
        &mut out,
        "kubeclaw_volume_delete_failures_total",
        "Managed volume PVC deletes of the sweep that failed, by class.",
        "counter",
    );
    for (class, n) in DELETE_FAILURES
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
    {
        out.push_str(&format!(
            "kubeclaw_volume_delete_failures_total{{class=\"{}\"}} {n}\n",
            esc(class)
        ));
    }
    family(
        &mut out,
        "kubeclaw_volume_active",
        "Live (non-erasing) managed volume rows at the last sweep of this process.",
        "gauge",
    );
    out.push_str(&format!("kubeclaw_volume_active {}\n", active()));
    out
}

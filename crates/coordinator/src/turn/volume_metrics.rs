//! The managed volume metric families (docs/specs/2026-11-26-v2-managed-volumes.md V14): process-global counters, rendered by
//! `metrics::render_all`. `kubeclaw_volume_active` is per process (whichever sweep ran last): use the maximum across replicas.

use std::collections::BTreeMap;
use std::sync::Mutex;

static CREATED: Mutex<BTreeMap<String, u64>> = Mutex::new(BTreeMap::new());
static DELETED: Mutex<BTreeMap<(String, &'static str), u64>> = Mutex::new(BTreeMap::new());
static BUSY: Mutex<BTreeMap<String, u64>> = Mutex::new(BTreeMap::new());
static DELETE_FAILURES: Mutex<BTreeMap<String, u64>> = Mutex::new(BTreeMap::new());
static ACTIVE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static ORPHAN_SWEEP_HELD: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The `reason` label values of `kubeclaw_volume_deleted_total`; anything else (`unprovisioned`, `create_failed`) counts as `other`.
const DELETE_REASONS: [&str; 5] = ["idle", "erased", "operator", "orphan", "task_ended"];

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

/// `kubeclaw_volume_orphan_sweep_held`: 1 while sweep step (d) is held after a restore (spec 9.3), else 0.
pub fn set_orphan_sweep_held(held: bool) {
    ORPHAN_SWEEP_HELD.store(u64::from(held), std::sync::atomic::Ordering::SeqCst);
}

pub fn orphan_sweep_held() -> bool {
    ORPHAN_SWEEP_HELD.load(std::sync::atomic::Ordering::SeqCst) == 1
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
    family(&mut out, "kubeclaw_volume_deleted_total", "Managed volumes removed after their PVC was gone, by class and reason (idle, erased, operator, orphan, task_ended, other).", "counter");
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
    family(
        &mut out,
        "kubeclaw_volume_orphan_sweep_held",
        "1 while orphan PVC deletion is held after a restore (release it with kubeclaw-admin volume orphans release), else 0.",
        "gauge",
    );
    out.push_str(&format!(
        "kubeclaw_volume_orphan_sweep_held {}\n",
        u64::from(orphan_sweep_held())
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_deletes_count_the_task_ended_reason() {
        record_deleted("unit_reasons", "task_ended");
        record_deleted("unit_reasons", "not-a-reason");
        assert_eq!(deleted("unit_reasons", "task_ended"), 1);
        assert_eq!(deleted("unit_reasons", "other"), 1);
        assert!(render().contains(
            "kubeclaw_volume_deleted_total{class=\"unit_reasons\",reason=\"task_ended\"} 1"
        ));
    }
}

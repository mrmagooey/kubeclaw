//! Metric families of the run file export. No label carries a path, an id, a user or a capability name.

use kubeclaw_metrics::{Counter, CounterVec, Gauge, Histogram};

static FILES: CounterVec = CounterVec::new(
    "kubeclaw_export_files_total",
    "Files seen in /work/out after a call, by outcome: exported, failed or the snake_case reason it was refused.",
    &["outcome"],
);
static BYTES: CounterVec = CounterVec::new(
    "kubeclaw_export_bytes_total",
    "Bytes moved by the export: in is pod to bucket, out is bucket to a reader.",
    &["direction"],
);
const MOVE_BOUNDS: &[f64] = &[0.1, 0.5, 1.0, 5.0, 15.0, 60.0, 180.0, 600.0];
static MOVE_SECONDS: Histogram = Histogram::new(
    "kubeclaw_export_move_seconds",
    "Seconds one call's file move took.",
    MOVE_BOUNDS,
);
static STORED_BYTES: Gauge = Gauge::new(
    "kubeclaw_export_stored_bytes",
    "Bytes held by committed exports (set by the leader sweep).",
);
static OBJECTS: Gauge = Gauge::new(
    "kubeclaw_export_objects",
    "Committed export objects (set by the leader sweep).",
);
static SWEPT: CounterVec = CounterVec::new(
    "kubeclaw_export_sweep_deleted_total",
    "Export rows the sweep took out, by reason: expired, erased or reclaimed.",
    &["reason"],
);
static BACKED_OFF: Gauge = Gauge::new(
    "kubeclaw_export_sweep_backed_off",
    "Export rows the sweep is backing off from after their object could not be removed (set by the leader sweep).",
);
static SWEEP_FAILURES: Counter = Counter::new(
    "kubeclaw_export_sweep_failures_total",
    "Sweep passes that failed.",
);
static READS: CounterVec = CounterVec::new(
    "kubeclaw_export_reads_total",
    "Export reads by surface (gateway, user, admin) and outcome: ok, aborted or integrity.",
    &["surface", "outcome"],
);
static AVAILABLE: Gauge = Gauge::new(
    "kubeclaw_export_storage_available",
    "1 when the export bucket answered the last probe, else 0.",
);

pub fn record_file(outcome: &'static str) {
    FILES.add(&[outcome], 1);
}

pub fn add_bytes(direction: &'static str, n: u64) {
    BYTES.add(&[direction], n);
}

pub fn observe_move(secs: f64) {
    MOVE_SECONDS.observe(secs);
}

pub fn set_stored(bytes: i64, objects: i64) {
    STORED_BYTES.set(bytes as f64);
    OBJECTS.set(objects as f64);
}

pub fn set_backed_off(rows: i64) {
    BACKED_OFF.set(rows as f64);
}

pub fn record_sweep(reason: &'static str, n: u64) {
    SWEPT.add(&[reason], n);
}

pub fn record_sweep_failure() {
    SWEEP_FAILURES.inc();
}

pub fn record_read(surface: &'static str, outcome: &'static str) {
    READS.add(&[surface, outcome], 1);
}

pub fn set_available(up: bool) {
    AVAILABLE.set(if up { 1.0 } else { 0.0 });
}

/// The families of this module; the label-less counters and gauges render with their zero value.
pub fn render(out: &mut String) {
    FILES.render(out);
    BYTES.render(out);
    MOVE_SECONDS.render(out);
    STORED_BYTES.render(out);
    OBJECTS.render(out);
    SWEPT.render(out);
    SWEEP_FAILURES.render(out);
    BACKED_OFF.render(out);
    READS.render(out);
    AVAILABLE.render(out);
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_family_renders() {
        super::record_file("exported");
        super::record_read("gateway", "ok");
        let mut out = String::new();
        super::render(&mut out);
        for (name, kind) in [
            ("kubeclaw_export_files_total", "counter"),
            ("kubeclaw_export_bytes_total", "counter"),
            ("kubeclaw_export_move_seconds", "histogram"),
            ("kubeclaw_export_stored_bytes", "gauge"),
            ("kubeclaw_export_objects", "gauge"),
            ("kubeclaw_export_sweep_deleted_total", "counter"),
            ("kubeclaw_export_sweep_failures_total", "counter"),
            ("kubeclaw_export_sweep_backed_off", "gauge"),
            ("kubeclaw_export_reads_total", "counter"),
            ("kubeclaw_export_storage_available", "gauge"),
        ] {
            assert!(
                out.contains(&format!("# TYPE {name} {kind}")),
                "{name}: {out}"
            );
        }
    }
}

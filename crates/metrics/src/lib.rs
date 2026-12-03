//! Dependency-free Prometheus text-exposition (0.0.4) primitives.
//!
//! All types have `const` constructors so they can live in `static`s.
//! Vec types take a fixed list of label names at construction; a call with the
//! wrong number of label values panics in debug builds and is a no-op in
//! release builds.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

/// Escape a label value: `\` -> `\\`, `"` -> `\"`, newline -> `\n`.
pub fn escape_label_value(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => o.push_str("\\\\"),
            '"' => o.push_str("\\\""),
            '\n' => o.push_str("\\n"),
            c => o.push(c),
        }
    }
    o
}

fn escape_help(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\n', "\\n")
}

fn header(out: &mut String, name: &str, help: &str, ty: &str) {
    let _ = write!(
        out,
        "# HELP {name} {}\n# TYPE {name} {ty}\n",
        escape_help(help)
    );
}

fn fmt_f64(v: f64) -> String {
    if v.is_nan() {
        "NaN".into()
    } else if v == f64::INFINITY {
        "+Inf".into()
    } else if v == f64::NEG_INFINITY {
        "-Inf".into()
    } else {
        format!("{v}")
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn labels_str(names: &[&str], values: &[String], extra: Option<(&str, &str)>) -> String {
    let mut parts: Vec<String> = names
        .iter()
        .zip(values)
        .map(|(n, v)| format!("{n}=\"{}\"", escape_label_value(v)))
        .collect();
    if let Some((n, v)) = extra {
        parts.push(format!("{n}=\"{}\"", escape_label_value(v)));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!("{{{}}}", parts.join(","))
    }
}

/// Monotonic u64 counter.
#[derive(Debug)]
pub struct Counter {
    name: &'static str,
    help: &'static str,
    v: AtomicU64,
}

impl Counter {
    pub const fn new(name: &'static str, help: &'static str) -> Self {
        Self {
            name,
            help,
            v: AtomicU64::new(0),
        }
    }
    pub fn inc(&self) {
        self.add(1);
    }
    pub fn add(&self, n: u64) {
        self.v.fetch_add(n, Ordering::Relaxed);
    }
    pub fn get(&self) -> u64 {
        self.v.load(Ordering::Relaxed)
    }
    pub fn render(&self, out: &mut String) {
        header(out, self.name, self.help, "counter");
        let _ = writeln!(out, "{} {}", self.name, self.get());
    }
}

/// f64 gauge stored as bits in an `AtomicU64`.
#[derive(Debug)]
pub struct Gauge {
    name: &'static str,
    help: &'static str,
    bits: AtomicU64,
}

fn gauge_add(a: &AtomicU64, d: f64) {
    let mut cur = a.load(Ordering::Relaxed);
    loop {
        let new = (f64::from_bits(cur) + d).to_bits();
        match a.compare_exchange_weak(cur, new, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(c) => cur = c,
        }
    }
}

impl Gauge {
    pub const fn new(name: &'static str, help: &'static str) -> Self {
        // 0.0f64 has all-zero bits.
        Self {
            name,
            help,
            bits: AtomicU64::new(0),
        }
    }
    pub fn set(&self, v: f64) {
        self.bits.store(v.to_bits(), Ordering::Relaxed);
    }
    pub fn inc(&self) {
        gauge_add(&self.bits, 1.0);
    }
    pub fn dec(&self) {
        gauge_add(&self.bits, -1.0);
    }
    pub fn add(&self, d: f64) {
        gauge_add(&self.bits, d);
    }
    pub fn get(&self) -> f64 {
        f64::from_bits(self.bits.load(Ordering::Relaxed))
    }
    pub fn render(&self, out: &mut String) {
        header(out, self.name, self.help, "gauge");
        let _ = writeln!(out, "{} {}", self.name, fmt_f64(self.get()));
    }
}

type Series = Mutex<BTreeMap<Vec<String>, Arc<AtomicU64>>>;

fn series_for(map: &Series, names: &[&str], values: &[&str]) -> Option<Arc<AtomicU64>> {
    if values.len() != names.len() {
        debug_assert!(false, "wrong number of label values");
        return None;
    }
    let key: Vec<String> = values.iter().map(|s| s.to_string()).collect();
    Some(lock(map).entry(key).or_default().clone())
}

/// Counter family with fixed label names.
#[derive(Debug)]
pub struct CounterVec {
    name: &'static str,
    help: &'static str,
    labels: &'static [&'static str],
    map: Series,
}

/// Handle to one counter series; obtained via [`CounterVec::with`].
#[derive(Debug, Clone)]
pub struct CounterHandle(Option<Arc<AtomicU64>>);

impl CounterHandle {
    pub fn inc(&self) {
        self.add(1);
    }
    pub fn add(&self, n: u64) {
        if let Some(a) = &self.0 {
            a.fetch_add(n, Ordering::Relaxed);
        }
    }
    pub fn get(&self) -> u64 {
        self.0.as_ref().map_or(0, |a| a.load(Ordering::Relaxed))
    }
}

impl CounterVec {
    pub const fn new(
        name: &'static str,
        help: &'static str,
        labels: &'static [&'static str],
    ) -> Self {
        Self {
            name,
            help,
            labels,
            map: Mutex::new(BTreeMap::new()),
        }
    }
    /// Series for the given label values (created on first use).
    /// Wrong arity: panics in debug, returns a no-op handle in release.
    pub fn with(&self, values: &[&str]) -> CounterHandle {
        CounterHandle(series_for(&self.map, self.labels, values))
    }
    pub fn inc(&self, values: &[&str]) {
        self.with(values).inc();
    }
    pub fn add(&self, values: &[&str], n: u64) {
        self.with(values).add(n);
    }
    pub fn render(&self, out: &mut String) {
        header(out, self.name, self.help, "counter");
        for (k, v) in lock(&self.map).iter() {
            let _ = writeln!(
                out,
                "{}{} {}",
                self.name,
                labels_str(self.labels, k, None),
                v.load(Ordering::Relaxed)
            );
        }
    }
}

/// Gauge family with fixed label names.
#[derive(Debug)]
pub struct GaugeVec {
    name: &'static str,
    help: &'static str,
    labels: &'static [&'static str],
    map: Series,
}

/// Handle to one gauge series; obtained via [`GaugeVec::with`].
#[derive(Debug, Clone)]
pub struct GaugeHandle(Option<Arc<AtomicU64>>);

impl GaugeHandle {
    pub fn set(&self, v: f64) {
        if let Some(a) = &self.0 {
            a.store(v.to_bits(), Ordering::Relaxed);
        }
    }
    pub fn inc(&self) {
        self.add(1.0);
    }
    pub fn dec(&self) {
        self.add(-1.0);
    }
    pub fn add(&self, d: f64) {
        if let Some(a) = &self.0 {
            gauge_add(a, d);
        }
    }
    pub fn get(&self) -> f64 {
        self.0
            .as_ref()
            .map_or(0.0, |a| f64::from_bits(a.load(Ordering::Relaxed)))
    }
}

impl GaugeVec {
    pub const fn new(
        name: &'static str,
        help: &'static str,
        labels: &'static [&'static str],
    ) -> Self {
        Self {
            name,
            help,
            labels,
            map: Mutex::new(BTreeMap::new()),
        }
    }
    /// Wrong arity: panics in debug, returns a no-op handle in release.
    pub fn with(&self, values: &[&str]) -> GaugeHandle {
        GaugeHandle(series_for(&self.map, self.labels, values))
    }
    pub fn set(&self, values: &[&str], v: f64) {
        self.with(values).set(v);
    }
    /// Remove one series (e.g. when the labelled entity disappears).
    pub fn remove(&self, values: &[&str]) {
        let key: Vec<String> = values.iter().map(|s| s.to_string()).collect();
        lock(&self.map).remove(&key);
    }
    pub fn render(&self, out: &mut String) {
        header(out, self.name, self.help, "gauge");
        for (k, v) in lock(&self.map).iter() {
            let _ = writeln!(
                out,
                "{}{} {}",
                self.name,
                labels_str(self.labels, k, None),
                fmt_f64(f64::from_bits(v.load(Ordering::Relaxed)))
            );
        }
    }
}

/// Histogram with fixed, ascending upper bounds (`+Inf` is implicit).
#[derive(Debug)]
pub struct Histogram {
    name: &'static str,
    help: &'static str,
    bounds: &'static [f64],
    inner: Mutex<HistInner>,
}

#[derive(Debug)]
struct HistInner {
    counts: Vec<u64>, // per-bucket (non-cumulative), len = bounds.len() + 1
    sum: f64,
    count: u64,
}

impl Histogram {
    pub const fn new(name: &'static str, help: &'static str, bounds: &'static [f64]) -> Self {
        Self {
            name,
            help,
            bounds,
            inner: Mutex::new(HistInner {
                counts: Vec::new(),
                sum: 0.0,
                count: 0,
            }),
        }
    }
    /// Records one observation. NaN is ignored: it belongs to no bucket and would poison `_sum` for the life of the process.
    pub fn observe(&self, v: f64) {
        if v.is_nan() {
            return;
        }
        let mut g = lock(&self.inner);
        if g.counts.is_empty() {
            g.counts = vec![0; self.bounds.len() + 1];
        }
        let idx = self
            .bounds
            .iter()
            .position(|b| v <= *b)
            .unwrap_or(self.bounds.len());
        g.counts[idx] += 1;
        g.sum += v;
        g.count += 1;
    }
    pub fn render(&self, out: &mut String) {
        header(out, self.name, self.help, "histogram");
        let g = lock(&self.inner);
        let mut cum = 0u64;
        for (i, b) in self.bounds.iter().enumerate() {
            cum += g.counts.get(i).copied().unwrap_or(0);
            let _ = writeln!(out, "{}_bucket{{le=\"{}\"}} {cum}", self.name, fmt_f64(*b));
        }
        let _ = writeln!(out, "{}_bucket{{le=\"+Inf\"}} {}", self.name, g.count);
        let _ = writeln!(out, "{}_sum {}", self.name, fmt_f64(g.sum));
        let _ = writeln!(out, "{}_count {}", self.name, g.count);
    }
}

/// Histogram family with fixed label names and fixed, ascending upper bounds (`+Inf` is implicit).
#[derive(Debug)]
pub struct HistogramVec {
    name: &'static str,
    help: &'static str,
    labels: &'static [&'static str],
    bounds: &'static [f64],
    map: Mutex<BTreeMap<Vec<String>, HistInner>>,
}

impl HistogramVec {
    pub const fn new(
        name: &'static str,
        help: &'static str,
        labels: &'static [&'static str],
        bounds: &'static [f64],
    ) -> Self {
        Self {
            name,
            help,
            labels,
            bounds,
            map: Mutex::new(BTreeMap::new()),
        }
    }
    /// Records one observation in the series for `values`. NaN is ignored. Wrong arity: panics in debug, no-op in release.
    pub fn observe(&self, values: &[&str], v: f64) {
        if v.is_nan() {
            return;
        }
        if values.len() != self.labels.len() {
            debug_assert!(false, "wrong number of label values");
            return;
        }
        let key: Vec<String> = values.iter().map(|s| s.to_string()).collect();
        let mut g = lock(&self.map);
        let h = g.entry(key).or_insert_with(|| HistInner {
            counts: vec![0; self.bounds.len() + 1],
            sum: 0.0,
            count: 0,
        });
        let idx = self
            .bounds
            .iter()
            .position(|b| v <= *b)
            .unwrap_or(self.bounds.len());
        h.counts[idx] += 1;
        h.sum += v;
        h.count += 1;
    }
    pub fn render(&self, out: &mut String) {
        header(out, self.name, self.help, "histogram");
        for (k, h) in lock(&self.map).iter() {
            let mut cum = 0u64;
            for (i, b) in self.bounds.iter().enumerate() {
                cum += h.counts.get(i).copied().unwrap_or(0);
                let l = labels_str(self.labels, k, Some(("le", &fmt_f64(*b))));
                let _ = writeln!(out, "{}_bucket{l} {cum}", self.name);
            }
            let l = labels_str(self.labels, k, Some(("le", "+Inf")));
            let _ = writeln!(out, "{}_bucket{l} {}", self.name, h.count);
            let l = labels_str(self.labels, k, None);
            let _ = writeln!(out, "{}_sum{l} {}", self.name, fmt_f64(h.sum));
            let _ = writeln!(out, "{}_count{l} {}", self.name, h.count);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static C: Counter = Counter::new("c_total", "A counter.");
    static CV: CounterVec = CounterVec::new("cv_total", "Vec.", &["a", "b"]);

    #[test]
    fn histogram_ignores_nan() {
        let h = Histogram::new("h_nan", "h", &[1.0]);
        h.observe(f64::NAN);
        h.observe(0.5);
        let mut s = String::new();
        h.render(&mut s);
        assert!(s.contains("h_nan_count 1\n") && s.contains("h_nan_sum 0.5\n"), "{s}");
    }

    #[test]
    fn histogram_vec_renders_sorted_series_with_cumulative_buckets() {
        static B: [f64; 2] = [1.0, 10.0];
        let h = HistogramVec::new("hv", "h", &["p"], &B);
        h.observe(&["b"], 5.0);
        h.observe(&["a"], 0.5);
        h.observe(&["a"], 50.0);
        h.observe(&["a"], f64::NAN);
        let mut s = String::new();
        h.render(&mut s);
        assert_eq!(
            s,
            "# HELP hv h\n# TYPE hv histogram\n\
             hv_bucket{p=\"a\",le=\"1\"} 1\nhv_bucket{p=\"a\",le=\"10\"} 1\nhv_bucket{p=\"a\",le=\"+Inf\"} 2\n\
             hv_sum{p=\"a\"} 50.5\nhv_count{p=\"a\"} 2\n\
             hv_bucket{p=\"b\",le=\"1\"} 0\nhv_bucket{p=\"b\",le=\"10\"} 1\nhv_bucket{p=\"b\",le=\"+Inf\"} 1\n\
             hv_sum{p=\"b\"} 5\nhv_count{p=\"b\"} 1\n"
        );
    }

    #[test]
    fn empty_histogram_vec_renders_header_only() {
        let h = HistogramVec::new("hv0", "h", &["p"], &[1.0]);
        let mut s = String::new();
        h.render(&mut s);
        assert_eq!(s, "# HELP hv0 h\n# TYPE hv0 histogram\n");
    }

    #[test]
    #[cfg(not(debug_assertions))]
    fn histogram_vec_wrong_arity_is_a_noop() {
        let h = HistogramVec::new("hv1", "h", &["p"], &[1.0]);
        h.observe(&["a", "b"], 1.0);
        let mut s = String::new();
        h.render(&mut s);
        assert_eq!(s, "# HELP hv1 h\n# TYPE hv1 histogram\n");
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic]
    fn histogram_vec_wrong_arity_panics_in_debug() {
        HistogramVec::new("hv2", "h", &["p"], &[1.0]).observe(&["a", "b"], 1.0);
    }

    #[test]
    fn counter_gauge_basics() {
        let c = Counter::new("c", "h");
        c.inc();
        c.add(4);
        assert_eq!(c.get(), 5);
        let mut s = String::new();
        c.render(&mut s);
        assert_eq!(s, "# HELP c h\n# TYPE c counter\nc 5\n");
        let g = Gauge::new("g", "h");
        g.set(2.5);
        g.inc();
        g.dec();
        g.dec();
        assert_eq!(g.get(), 1.5);
        let mut s = String::new();
        g.render(&mut s);
        assert_eq!(s, "# HELP g h\n# TYPE g gauge\ng 1.5\n");
    }

    #[test]
    fn statics_compile() {
        C.inc();
        assert!(C.get() >= 1);
        CV.inc(&["x", "y"]);
        assert!(CV.with(&["x", "y"]).get() >= 1);
    }

    #[test]
    fn vec_sorted_and_escaped() {
        let v = CounterVec::new("v", "he\\lp\nx", &["k", "j"]);
        v.inc(&["b", "1"]);
        v.inc(&["a", "q\"\\\n"]);
        v.add(&["a", "q\"\\\n"], 2);
        let mut s = String::new();
        v.render(&mut s);
        assert_eq!(
            s,
            "# HELP v he\\\\lp\\nx\n# TYPE v counter\n\
             v{k=\"a\",j=\"q\\\"\\\\\\n\"} 3\nv{k=\"b\",j=\"1\"} 1\n"
        );
        let g = GaugeVec::new("gv", "h", &["k"]);
        g.set(&["z"], 1.0);
        g.set(&["a"], 2.0);
        g.remove(&["z"]);
        let mut s = String::new();
        g.render(&mut s);
        assert_eq!(s, "# HELP gv h\n# TYPE gv gauge\ngv{k=\"a\"} 2\n");
    }

    #[test]
    fn empty_vec_renders_header() {
        let v = CounterVec::new("e", "h", &["k"]);
        let mut s = String::new();
        v.render(&mut s);
        assert_eq!(s, "# HELP e h\n# TYPE e counter\n");
    }

    #[test]
    fn histogram_cumulative() {
        static B: [f64; 3] = [0.1, 1.0, 10.0];
        let h = Histogram::new("h", "h", &B);
        let mut s = String::new();
        h.render(&mut s);
        assert!(s.contains("h_bucket{le=\"+Inf\"} 0\nh_sum 0\nh_count 0\n"));
        h.observe(0.05);
        h.observe(0.5);
        h.observe(1.0);
        h.observe(100.0);
        let mut s = String::new();
        h.render(&mut s);
        assert_eq!(
            s,
            "# HELP h h\n# TYPE h histogram\n\
             h_bucket{le=\"0.1\"} 1\nh_bucket{le=\"1\"} 3\nh_bucket{le=\"10\"} 3\n\
             h_bucket{le=\"+Inf\"} 4\nh_sum 101.55\nh_count 4\n"
        );
    }

    #[test]
    fn concurrent_increments() {
        static CC: Counter = Counter::new("cc", "h");
        static VV: CounterVec = CounterVec::new("vv", "h", &["k"]);
        static GG: Gauge = Gauge::new("gg", "h");
        let hs: Vec<_> = (0..8)
            .map(|_| {
                std::thread::spawn(|| {
                    for _ in 0..1000 {
                        CC.inc();
                        VV.inc(&["x"]);
                        GG.inc();
                    }
                })
            })
            .collect();
        for h in hs {
            h.join().unwrap();
        }
        assert_eq!(CC.get(), 8000);
        assert_eq!(VV.with(&["x"]).get(), 8000);
        assert_eq!(GG.get(), 8000.0);
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic]
    fn wrong_arity_panics_in_debug() {
        CV.inc(&["only-one"]);
    }
}

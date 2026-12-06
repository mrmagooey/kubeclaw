//! Compile and scan (docs/specs/2026-11-29-v2-tool-output-rules.md 7.1, 7.3). Detection is one pass per text unit: a `RegexSet` for the
//! patterns and one `aho-corasick` automaton for the literals. Spans are collected only for the rules that hit, over the original
//! text, merged, and replaced positionally, so a marker is never re-matched and the result does not depend on rule order.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aho_corasick::{AhoCorasick, MatchKind};
use regex::{Regex, RegexBuilder, RegexSet, RegexSetBuilder};

use super::snapshot::{Snapshot, Source};

/// One regex's compiled-size limit (spec 6.3) and its lazy-DFA cache limit.
pub(crate) const REGEX_SIZE_LIMIT: usize = 1024 * 1024;
pub(crate) const REGEX_DFA_LIMIT: usize = 2 * 1024 * 1024;
/// The combined `RegexSet` limits never exceed this, whatever the number of rules.
const SET_LIMIT_CAP: usize = 64 * 1024 * 1024;
/// A text unit never grows past `max(2 x input, 64 KiB)` (spec 7.4).
const GROWTH_FLOOR: usize = 64 * 1024;
/// More spans than this in one text unit is withheld as a growth-bound overrun (memory bound; not in the spec's wording).
const MAX_SPANS: usize = 1 << 20;
/// The scan checks its cancel flag and deadline at least this often while replacing.
const REPLACE_CHECK_EVERY: usize = 256;

/// Compiles one rule's pattern with the spec 6.3 limits. A pattern that can match invalid UTF-8 (`(?-u)` byte classes) does not
/// compile as a `&str` regex; one that matches the empty string would redact everywhere and is refused. The error is the regex
/// crate's own message (or a fixed text) and is the only place a pattern fragment may be quoted.
pub(crate) fn compile_regex(pattern: &str) -> Result<Regex, String> {
    let re = RegexBuilder::new(pattern)
        .size_limit(REGEX_SIZE_LIMIT)
        .dfa_size_limit(REGEX_DFA_LIMIT)
        .build()
        // The compiler's own text quotes the pattern, which an error must not.
        .map_err(|e| match e {
            regex::Error::CompiledTooBig(_) => "the pattern is too large to compile".to_string(),
            _ => "the pattern is not a valid regular expression".to_string(),
        })?;
    if re.is_match("") {
        return Err("the pattern matches the empty string".to_string());
    }
    Ok(re)
}

/// One `RegexSet` over `patterns` with limits that scale with their number (the per-rule limits do not make the sum fit in a
/// set's one limit).
pub(crate) fn build_set(patterns: &[String]) -> Result<RegexSet, regex::Error> {
    let n = patterns.len().max(1);
    RegexSetBuilder::new(patterns)
        .size_limit((n * REGEX_SIZE_LIMIT).min(SET_LIMIT_CAP))
        .dfa_size_limit((n * REGEX_DFA_LIMIT).min(SET_LIMIT_CAP))
        .build()
}

/// One automaton over the literal values: standard match kind (overlapping search), byte-exact, case-sensitive.
pub(crate) fn build_literals(values: &[String]) -> Result<AhoCorasick, aho_corasick::BuildError> {
    AhoCorasick::builder().match_kind(MatchKind::Standard).build(values)
}

/// Test hooks and counters shared between the handle and the blocking scan.
#[derive(Default)]
pub(crate) struct Hooks {
    /// Sleep this many milliseconds at every scan checkpoint (0 = off).
    pub delay_ms: AtomicU64,
    /// The next scan panics once (a test of the join-error path).
    pub panic_next: AtomicBool,
    /// `RegexSet::matches` calls.
    pub set_scans: AtomicU64,
    /// Detection passes of the literal automaton.
    pub ac_scans: AtomicU64,
    /// `Regex::find_iter` calls plus restricted literal span passes: spans are only collected for rules that hit.
    pub find_iters: AtomicU64,
    /// Scans that stopped at a checkpoint because of the cancel flag or the deadline.
    pub cancel_exits: AtomicU64,
}

/// What one scan runs under: the cancel flag, the deadline and the hooks.
pub(crate) struct Ctx {
    pub cancel: AtomicBool,
    pub deadline: Instant,
    pub hooks: Arc<Hooks>,
}

/// Why a scan stopped without a result. Every variant is an overrun: the result is withheld and counted.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Abort {
    Cancelled,
    Deadline,
    Growth,
}

impl Ctx {
    pub(crate) fn new(budget: Duration, hooks: Arc<Hooks>) -> Self {
        Ctx { cancel: AtomicBool::new(false), deadline: Instant::now() + budget, hooks }
    }

    /// Between units and between replacements: the test delay, then the cancel flag and the deadline.
    pub(crate) fn checkpoint(&self) -> Result<(), Abort> {
        let delay = self.hooks.delay_ms.load(Ordering::Relaxed);
        if delay > 0 {
            std::thread::sleep(Duration::from_millis(delay));
        }
        if self.cancel.load(Ordering::Relaxed) {
            return Err(Abort::Cancelled);
        }
        if Instant::now() >= self.deadline {
            return Err(Abort::Deadline);
        }
        Ok(())
    }
}

/// The rules (indexes into `snap.rules`) of `applicable` that hit `text`: one `RegexSet` pass and one automaton pass, nothing
/// else. Rules that cannot compile (synthetic withholds) hit every non-empty text.
pub(crate) fn detect(snap: &Snapshot, applicable: &[bool], text: &str, ctx: &Ctx) -> BTreeSet<usize> {
    let mut hit = BTreeSet::new();
    if text.is_empty() {
        return hit;
    }
    if let Some(set) = &snap.regex_set {
        if snap.regex_rule.iter().any(|&r| applicable[r]) {
            ctx.hooks.set_scans.fetch_add(1, Ordering::Relaxed);
            for i in set.matches(text).iter() {
                let rule = snap.regex_rule[i];
                if applicable[rule] {
                    hit.insert(rule);
                }
            }
        }
    }
    if let Some(ac) = &snap.literals {
        if snap.literal_rule.iter().any(|&r| applicable[r]) {
            ctx.hooks.ac_scans.fetch_add(1, Ordering::Relaxed);
            for m in ac.find_overlapping_iter(text) {
                let rule = snap.literal_rule[m.pattern().as_usize()];
                if applicable[rule] {
                    hit.insert(rule);
                }
            }
        }
    }
    for &rule in &snap.any_rules {
        if applicable[rule] {
            hit.insert(rule);
        }
    }
    hit
}

#[derive(Clone, Copy)]
struct Span {
    start: usize,
    end: usize,
    rule: usize,
}

/// `text` with every merged span of the `hit` rules replaced by one marker. Spans are found over the original text, sorted by start
/// (longer first, then rule name order), and merged when overlapping or touching; the marker is the first span's rule's.
pub(crate) fn redact(snap: &Snapshot, hit: &BTreeSet<usize>, text: &str, ctx: &Ctx) -> Result<String, Abort> {
    let mut spans: Vec<Span> = Vec::new();
    let mut literal_hit = false;
    for &rule in hit {
        ctx.checkpoint()?;
        match snap.rules[rule].source {
            Source::Regex(idx) => {
                ctx.hooks.find_iters.fetch_add(1, Ordering::Relaxed);
                for m in snap.regexes[idx].find_iter(text) {
                    if m.start() == m.end() {
                        continue;
                    }
                    spans.push(Span { start: m.start(), end: m.end(), rule });
                    if spans.len() > MAX_SPANS {
                        return Err(Abort::Growth);
                    }
                }
            }
            Source::Literal => literal_hit = true,
            Source::Any => spans.push(Span { start: 0, end: text.len(), rule }),
        }
    }
    if literal_hit {
        if let Some(ac) = &snap.literals {
            ctx.checkpoint()?;
            ctx.hooks.find_iters.fetch_add(1, Ordering::Relaxed);
            for m in ac.find_overlapping_iter(text) {
                let rule = snap.literal_rule[m.pattern().as_usize()];
                if hit.contains(&rule) {
                    spans.push(Span { start: m.start(), end: m.end(), rule });
                    if spans.len() > MAX_SPANS {
                        return Err(Abort::Growth);
                    }
                }
            }
        }
    }
    spans.sort_by(|a, b| a.start.cmp(&b.start).then((b.end - b.start).cmp(&(a.end - a.start))).then(a.rule.cmp(&b.rule)));
    let bound = (2 * text.len()).max(GROWTH_FLOOR);
    let mut out = String::with_capacity(text.len().min(bound));
    let mut cursor = 0usize;
    let mut regions = 0usize;
    let mut iter = spans.into_iter();
    let mut current = iter.next();
    while let Some(first) = current {
        let (start, mut end) = (first.start, first.end);
        current = None;
        for s in iter.by_ref() {
            if s.start <= end {
                end = end.max(s.end);
            } else {
                current = Some(s);
                break;
            }
        }
        out.push_str(&text[cursor..start]);
        out.push_str(&snap.rules[first.rule].marker);
        cursor = end;
        if out.len() > bound {
            return Err(Abort::Growth);
        }
        regions += 1;
        if regions.is_multiple_of(REPLACE_CHECK_EVERY) {
            ctx.checkpoint()?;
        }
    }
    out.push_str(&text[cursor..]);
    if out.len() > bound {
        return Err(Abort::Growth);
    }
    Ok(out)
}

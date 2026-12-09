//! The compiled rule snapshot (docs/specs/2026-11-29-v2-tool-output-rules.md 7.1). Built from the enabled stored rows only. A row that
//! cannot be compiled (a direct database edit; the API cannot store one) becomes a synthetic `withhold` rule over the same tools that
//! matches every non-empty text, so a bad rule fails closed instead of letting its tools through; the build is counted and logged
//! without the pattern or the rule name.

use std::collections::HashSet;

use aho_corasick::AhoCorasick;
use kubeclaw_store::tool_output_rule::ToolOutputRule;
use regex::{Regex, RegexSet};

use super::engine;
use super::validate;

pub(crate) enum Tools {
    All,
    Named(HashSet<String>),
}

impl Tools {
    /// Exact string equality; no tool name (a capability task with no origin tool) matches only `*` rules.
    pub(crate) fn applies(&self, tool: Option<&str>) -> bool {
        match self {
            Tools::All => true,
            Tools::Named(names) => tool.is_some_and(|t| names.contains(t)),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Source {
    /// Index into `Snapshot::regexes` (and the `RegexSet`).
    Regex(usize),
    /// A pattern of the literal automaton.
    Literal,
    /// A synthetic rule that matches every non-empty text.
    Any,
}

pub(crate) struct CompiledRule {
    pub name: String,
    pub withhold: bool,
    pub drop_rich: bool,
    /// `[redacted]` or `[redacted: <label>]`, precomputed.
    pub marker: String,
    pub tools: Tools,
    /// The stored `apply_to_nested` flag (a synthetic rule of an unwired handle sets it, so it fails closed in both scopes).
    pub apply_to_nested: bool,
    pub source: Source,
}

pub(crate) struct Snapshot {
    pub generation: u64,
    /// Enabled rules in name order.
    pub rules: Vec<CompiledRule>,
    pub regex_set: Option<RegexSet>,
    /// One per `RegexSet` pattern, same order.
    pub regexes: Vec<Regex>,
    /// `RegexSet` pattern index -> rule index.
    pub regex_rule: Vec<usize>,
    pub literals: Option<AhoCorasick>,
    /// Automaton pattern id -> rule index.
    pub literal_rule: Vec<usize>,
    /// Rule indexes of the synthetic rules.
    pub any_rules: Vec<usize>,
}

impl Snapshot {
    pub(crate) fn empty() -> Snapshot {
        Snapshot {
            generation: 0,
            rules: Vec::new(),
            regex_set: None,
            regexes: Vec::new(),
            regex_rule: Vec::new(),
            literals: None,
            literal_rule: Vec::new(),
            any_rules: Vec::new(),
        }
    }
}

impl Snapshot {
    /// One synthetic withhold rule over every tool: what an unwired handle uses so that a missing wiring fails closed.
    ///
    /// The synthetic rule fires on every non-empty text unit; a result with only non-text blocks (images, blobs) is not withheld,
    /// consistent with "non-text never matches".
    pub(crate) fn withhold_all() -> Snapshot {
        let mut snap = Snapshot::empty();
        snap.rules.push(CompiledRule {
            name: String::new(),
            withhold: true,
            drop_rich: false,
            marker: marker(&None),
            tools: Tools::All,
            apply_to_nested: true,
            source: Source::Any,
        });
        snap.any_rules.push(0);
        snap
    }
}

/// Splits a stored `tools` list: `(tools, ok)`. A `*` anywhere means every tool; entries that are not valid tool names (a NULL or
/// empty element a direct INSERT slipped past the CHECK, a bad character, `*` mixed with names) make the rule invalid but their
/// valid siblings still apply, so the synthetic withhold covers what the row names. A row whose entries are ALL invalid therefore
/// names no tool and applies to none; a row mixing `*` with names is `Tools::All` (and invalid, so it withholds every tool).
fn parse_tools(stored: &[String]) -> (Tools, bool) {
    let mut ok = !stored.is_empty();
    let mut names = HashSet::new();
    let mut all = false;
    for t in stored {
        if t == "*" {
            all = true;
            ok &= stored.len() == 1;
        } else if validate::valid_tool_name(t) {
            names.insert(t.clone());
        } else {
            ok = false;
        }
    }
    (if all { Tools::All } else { Tools::Named(names) }, ok)
}

fn marker(label: &Option<String>) -> String {
    match label {
        Some(l) => format!("[redacted: {l}]"),
        None => "[redacted]".to_string(),
    }
}

/// A rule awaiting the set/automaton build.
enum Pending {
    Regex { pattern: String, re: Regex },
    Literal(String),
    Broken,
}

/// Builds a snapshot from stored rows (any order, disabled ones ignored). Never fails.
pub(crate) fn build(mut rows: Vec<ToolOutputRule>, generation: u64) -> Snapshot {
    rows.retain(|r| r.enabled);
    rows.sort_by(|a, b| a.name.cmp(&b.name));
    let mut errors = 0usize;
    let mut rules: Vec<CompiledRule> = Vec::with_capacity(rows.len());
    let mut pending: Vec<Pending> = Vec::with_capacity(rows.len());
    for row in &rows {
        let (tools, tools_ok) = parse_tools(&row.tools);
        let mut withhold = row.action != "redact";
        let mut p = match row.matcher.kind.as_str() {
            "regex" => match engine::compile_regex(&row.matcher.value) {
                Ok(re) => Pending::Regex { pattern: row.matcher.value.clone(), re },
                Err(_) => Pending::Broken,
            },
            "literal" if !row.matcher.value.is_empty() => Pending::Literal(row.matcher.value.clone()),
            _ => Pending::Broken,
        };
        if !tools_ok {
            p = Pending::Broken;
        }
        if matches!(p, Pending::Broken) {
            errors += 1;
            withhold = true;
        }
        rules.push(CompiledRule {
            name: row.name.clone(),
            withhold,
            drop_rich: row.rich == "drop",
            marker: marker(&row.label),
            tools,
            apply_to_nested: row.apply_to_nested,
            source: Source::Any,
        });
        pending.push(p);
    }

    // The set: when it cannot be built the regex rules fail closed as a group.
    let mut patterns: Vec<String> = Vec::new();
    for p in &pending {
        if let Pending::Regex { pattern, .. } = p {
            patterns.push(pattern.clone());
        }
    }
    let mut regex_set = None;
    if !patterns.is_empty() {
        match engine::build_set(&patterns) {
            Ok(set) => regex_set = Some(set),
            Err(_) => {
                for (rule, p) in rules.iter_mut().zip(pending.iter_mut()) {
                    if matches!(p, Pending::Regex { .. }) {
                        *p = Pending::Broken;
                        rule.withhold = true;
                        errors += 1;
                    }
                }
            }
        }
    }
    let values: Vec<String> = pending.iter().filter_map(|p| if let Pending::Literal(v) = p { Some(v.clone()) } else { None }).collect();
    let mut literals = None;
    if !values.is_empty() {
        match engine::build_literals(&values) {
            Ok(ac) => literals = Some(ac),
            Err(_) => {
                for (rule, p) in rules.iter_mut().zip(pending.iter_mut()) {
                    if matches!(p, Pending::Literal(_)) {
                        *p = Pending::Broken;
                        rule.withhold = true;
                        errors += 1;
                    }
                }
            }
        }
    }

    let mut regexes = Vec::new();
    let mut regex_rule = Vec::new();
    let mut literal_rule = Vec::new();
    let mut any_rules = Vec::new();
    for (i, (rule, p)) in rules.iter_mut().zip(pending).enumerate() {
        match p {
            Pending::Regex { re, .. } => {
                rule.source = Source::Regex(regexes.len());
                regexes.push(re);
                regex_rule.push(i);
            }
            Pending::Literal(_) => {
                rule.source = Source::Literal;
                literal_rule.push(i);
            }
            Pending::Broken => {
                rule.source = Source::Any;
                any_rules.push(i);
            }
        }
    }
    for _ in 0..errors {
        super::metrics::record_build_error();
    }
    if errors > 0 {
        tracing::error!(rules = errors, "stored tool output rules cannot be compiled; the tools they name are withheld");
    }
    Snapshot { generation, rules, regex_set, regexes, regex_rule, literals, literal_rule, any_rules }
}

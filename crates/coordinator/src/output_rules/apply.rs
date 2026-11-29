//! Result shaping (docs/specs/2026-11-29-v2-tool-output-rules.md 7.3, 7.4): finds the text units of a result, runs the engine over them
//! and rebuilds the result. Runs inside `spawn_blocking`; every step that can take time goes through `Ctx::checkpoint`.

use std::collections::BTreeSet;
use std::sync::atomic::Ordering;

use serde_json::{json, Value};

use super::engine::{self, Abort, Ctx};
use super::snapshot::Snapshot;
use super::{Filtered, Hit, Shape, WITHHELD};

/// The finished scan of one result.
pub(crate) struct Done {
    pub value: Value,
    pub filtered: Filtered,
    pub hits: Vec<Hit>,
    pub dropped_rich: bool,
}

/// The withhold form of a result for its shape. Names no rule, tool or count.
pub(crate) fn withheld_value(shape: Shape) -> Value {
    match shape {
        Shape::McpResult => json!({"content": [{"type": "text", "text": WITHHELD}], "isError": true}),
        Shape::Blocks => json!([{"type": "text", "text": WITHHELD}]),
        Shape::Plain => Value::String(WITHHELD.to_string()),
    }
}

fn is_text_block(block: &Value) -> bool {
    block.get("type").and_then(Value::as_str) == Some("text") && block.get("text").is_some_and(Value::is_string)
}

/// The block list of a result, when the value has the shape's form.
fn blocks_mut(value: &mut Value, shape: Shape) -> Option<&mut Vec<Value>> {
    match shape {
        Shape::McpResult => value.get_mut("content").and_then(Value::as_array_mut),
        Shape::Blocks => value.as_array_mut(),
        Shape::Plain => None,
    }
}

pub(crate) fn run(snap: &Snapshot, applicable: &[bool], mut value: Value, shape: Shape, ctx: &Ctx) -> Result<Done, Abort> {
    match run_inner(snap, applicable, &mut value, shape, ctx) {
        Ok(Some((filtered, hits, dropped_rich))) => {
            if filtered == Filtered::Withheld {
                value = withheld_value(shape);
            }
            Ok(Done { value, filtered, hits, dropped_rich })
        }
        Ok(None) => Ok(Done { value, filtered: Filtered::None, hits: Vec::new(), dropped_rich: false }),
        Err(abort) => {
            if matches!(abort, Abort::Cancelled | Abort::Deadline) {
                ctx.hooks.cancel_exits.fetch_add(1, Ordering::Relaxed);
            }
            Err(abort)
        }
    }
}

/// `Ok(None)`: no applicable rule hit and `value` is untouched. Otherwise the outcome; for a withhold `value` is left as it was
/// (the caller replaces it).
fn run_inner(
    snap: &Snapshot,
    applicable: &[bool],
    value: &mut Value,
    shape: Shape,
    ctx: &Ctx,
) -> Result<Option<(Filtered, Vec<Hit>, bool)>, Abort> {
    if ctx.hooks.panic_next.swap(false, Ordering::SeqCst) {
        panic!("test panic inside the output rule scan");
    }
    // Detection: one pass per text unit.
    let mut hit_rules: BTreeSet<usize> = BTreeSet::new();
    let mut unit_hits: Vec<(Option<usize>, BTreeSet<usize>)> = Vec::new();
    match shape {
        Shape::Plain => {
            if let Value::String(s) = &*value {
                ctx.checkpoint()?;
                let hit = engine::detect(snap, applicable, s, ctx);
                if !hit.is_empty() {
                    hit_rules.extend(&hit);
                    unit_hits.push((None, hit));
                }
            }
        }
        _ => {
            if let Some(blocks) = blocks_mut(value, shape) {
                for (i, block) in blocks.iter().enumerate() {
                    if !is_text_block(block) {
                        continue;
                    }
                    ctx.checkpoint()?;
                    let text = block.get("text").and_then(Value::as_str).unwrap_or("");
                    let hit = engine::detect(snap, applicable, text, ctx);
                    if !hit.is_empty() {
                        hit_rules.extend(&hit);
                        unit_hits.push((Some(i), hit));
                    }
                }
            }
        }
    }
    if hit_rules.is_empty() {
        return Ok(None);
    }
    let hits: Vec<Hit> =
        hit_rules.iter().map(|&r| Hit { rule: snap.rules[r].name.clone(), withhold: snap.rules[r].withhold }).collect();
    if hit_rules.iter().any(|&r| snap.rules[r].withhold) {
        return Ok(Some((Filtered::Withheld, hits, false)));
    }

    // Redaction of the units with hits.
    for (index, hit) in &unit_hits {
        ctx.checkpoint()?;
        match index {
            None => {
                if let Value::String(s) = &*value {
                    let out = engine::redact(snap, hit, s, ctx)?;
                    *value = Value::String(out);
                }
            }
            Some(i) => {
                if let Some(blocks) = blocks_mut(value, shape) {
                    let text = blocks[*i].get("text").and_then(Value::as_str).unwrap_or("");
                    let out = engine::redact(snap, hit, text, ctx)?;
                    blocks[*i]["text"] = Value::String(out);
                }
            }
        }
    }
    let mut dropped_rich = false;
    if hit_rules.iter().any(|&r| snap.rules[r].drop_rich) {
        if let Some(blocks) = blocks_mut(value, shape) {
            let before = blocks.len();
            blocks.retain(is_text_block);
            dropped_rich = blocks.len() != before;
        }
    }
    Ok(Some((Filtered::Redacted, hits, dropped_rich)))
}

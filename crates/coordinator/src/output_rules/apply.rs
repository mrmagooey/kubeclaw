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

/// Where in a block one scannable string lives.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Field {
    /// `{"type":"text","text"}`.
    Text,
    /// `{"type":"resource","resource":{"text"}}` without a `blob`: model-visible text exactly like a text block (`turn/rich.rs`).
    ResourceText,
    /// `{"type":"resource","resource":{"uri"}}` of a text resource: the user-visible attachment filename (`name_hint` in `turn/rich.rs`).
    ResourceUri,
    /// `{"type":"resource_link","uri"}`: the model sees `[link: <uri>]`.
    LinkUri,
    /// `{"type":"resource_link","title"}`: staged for the user as the link title.
    LinkTitle,
    /// `{"type":"resource_link","name"}`: the title when no `title` is present.
    LinkName,
}

const FIELDS: [Field; 6] = [Field::Text, Field::ResourceText, Field::ResourceUri, Field::LinkUri, Field::LinkTitle, Field::LinkName];

/// The resource of a text resource block: binary exactly when `blob` is a string (`turn/rich.rs`), so a null or non-string `blob` is
/// still rendered, and therefore scanned, as text.
fn text_resource(block: &Value) -> Option<&Value> {
    let res = block.get("resource")?;
    if res.get("blob").and_then(Value::as_str).is_some() {
        return None;
    }
    Some(res)
}

fn field_slot(block: &Value, field: Field) -> Option<&Value> {
    let ty = block.get("type").and_then(Value::as_str);
    let slot = match (field, ty) {
        (Field::Text, Some("text")) => block.get("text"),
        (Field::ResourceText, Some("resource")) => {
            // A string `blob` makes the resource binary: exempt.
            text_resource(block)?.get("text")
        }
        (Field::ResourceUri, Some("resource")) => {
            let res = text_resource(block)?;
            // Only a resource rendered as text (`text` is a string) names an attachment.
            res.get("text").filter(|t| t.is_string())?;
            res.get("uri")
        }
        (Field::LinkUri, Some("resource_link")) => block.get("uri"),
        (Field::LinkTitle, Some("resource_link")) => block.get("title"),
        (Field::LinkName, Some("resource_link")) => block.get("name"),
        _ => None,
    };
    slot.filter(|v| v.is_string())
}

fn field_text(block: &Value, field: Field) -> Option<&str> {
    field_slot(block, field).and_then(Value::as_str)
}

fn set_field(block: &mut Value, field: Field, text: String) {
    let slot = match field {
        Field::Text => block.get_mut("text"),
        Field::ResourceText => block.get_mut("resource").and_then(|r| r.get_mut("text")),
        Field::ResourceUri => block.get_mut("resource").and_then(|r| r.get_mut("uri")),
        Field::LinkUri => block.get_mut("uri"),
        Field::LinkTitle => block.get_mut("title"),
        Field::LinkName => block.get_mut("name"),
    };
    if let Some(slot) = slot {
        *slot = Value::String(text);
    }
}

/// A block that is text for the model (kept by `rich: drop`): a text block or a text resource.
fn is_text_block(block: &Value) -> bool {
    field_slot(block, Field::Text).is_some() || field_slot(block, Field::ResourceText).is_some()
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
    let mut unit_hits: Vec<(Option<(usize, Field)>, BTreeSet<usize>)> = Vec::new();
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
                    for field in FIELDS {
                        let Some(text) = field_text(block, field) else {
                            continue;
                        };
                        ctx.checkpoint()?;
                        let hit = engine::detect(snap, applicable, text, ctx);
                        if !hit.is_empty() {
                            hit_rules.extend(&hit);
                            unit_hits.push((Some((i, field)), hit));
                        }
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
            Some((i, field)) => {
                if let Some(blocks) = blocks_mut(value, shape) {
                    let text = field_text(&blocks[*i], *field).unwrap_or("");
                    let out = engine::redact(snap, hit, text, ctx)?;
                    set_field(&mut blocks[*i], *field, out);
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

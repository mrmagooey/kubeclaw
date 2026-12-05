//! The one timestamp format of the admin REST surface (docs/specs/2026-12-06-v2-api-consistency.md convention 9): RFC 3339 in UTC with
//! a `Z` suffix and millisecond precision, `2026-12-06T09:30:00.123Z`. Every route converted to the conventions renders its instants
//! through [`rfc3339`]; later cycles move the rest.
//! Calendar days are not instants and stay `YYYY-MM-DD`.

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::Value;

/// `2026-12-06T09:30:00.123Z`.
pub(crate) fn rfc3339(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// [`rfc3339`] of an optional instant as a JSON value (`null` when absent).
pub(crate) fn value(t: Option<DateTime<Utc>>) -> Value {
    t.map_or(Value::Null, |t| Value::String(rfc3339(t)))
}

/// Rewrites every string under a key ending in `_at` that parses as an RFC 3339 instant to [`rfc3339`], recursively. For objects built
/// by code shared with main routes (approval and run views), whose own serialization keeps its old precision until cycle D. Keys that
/// hold caller or model text (`arguments`, `result`, `task`) are not entered.
pub(crate) fn canonicalize(v: &mut Value) {
    match v {
        Value::Object(m) => {
            for (k, x) in m.iter_mut() {
                match x {
                    Value::String(s) if k.ends_with("_at") => {
                        if let Ok(t) = DateTime::parse_from_rfc3339(s) {
                            *s = rfc3339(t.with_timezone(&Utc));
                        }
                    }
                    _ if matches!(k.as_str(), "arguments" | "result" | "task") => {}
                    _ => canonicalize(x),
                }
            }
        }
        Value::Array(a) => a.iter_mut().for_each(canonicalize),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_format_is_milliseconds_with_z() {
        let t: DateTime<Utc> = "2026-12-06T09:30:00.123456789+00:00".parse().unwrap();
        assert_eq!(rfc3339(t), "2026-12-06T09:30:00.123Z");
        let t: DateTime<Utc> = "2026-12-06T09:30:00Z".parse().unwrap();
        assert_eq!(rfc3339(t), "2026-12-06T09:30:00.000Z");
        assert_eq!(value(None), Value::Null);
    }

    #[test]
    fn canonicalize_rewrites_instants_under_at_keys_and_leaves_user_text_alone() {
        let mut v = json!({
            "created_at": "2026-12-06T09:30:00.123456+00:00",
            "note": "2026-12-06T09:30:00+00:00",
            "agent_run": {"started_at": "2026-12-06T09:30:00Z", "ended_at": null},
            "arguments": {"due_at": "2026-12-06T09:30:00+00:00"},
        });
        canonicalize(&mut v);
        assert_eq!(v["created_at"], "2026-12-06T09:30:00.123Z");
        assert_eq!(v["note"], "2026-12-06T09:30:00+00:00");
        assert_eq!(v["agent_run"]["started_at"], "2026-12-06T09:30:00.000Z");
        assert_eq!(v["arguments"]["due_at"], "2026-12-06T09:30:00+00:00");
    }
}

//! The one timestamp format of the admin REST surface (docs/specs/2026-12-06-v2-api-consistency.md convention 9): RFC 3339 in UTC with
//! a `Z` suffix and millisecond precision, `2026-12-06T09:30:00.123Z`. Every route converted to the conventions renders its instants
//! through [`rfc3339`]; later cycles move the rest.
//! Calendar days are not instants and stay `YYYY-MM-DD`.
//!
//! Three ways in, by what builds the view: [`ser`] (`#[serde(serialize_with = ...)]`) on a view struct's instant fields, [`value`] for a
//! view built as `serde_json::Value`, and [`instants`] for an object produced by shared code, with an explicit list of keys. Request
//! parsing of an instant ([`parse`]) accepts any RFC 3339 offset and precision.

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

/// Parses a request instant: RFC 3339 with any offset and any fractional precision, normalized to UTC.
pub(crate) fn parse(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

/// A `since` / `until` query value: RFC 3339 with any offset or `None`; anything else is `400 invalid_<name>` naming the parameter.
/// A window is half-open, `[since, until)`.
#[allow(clippy::result_large_err)]
pub(crate) fn instant_param(
    name: &str,
    raw: Option<&str>,
) -> Result<Option<DateTime<Utc>>, super::error::AdminError> {
    raw.map(|s| {
        parse(s).ok_or_else(|| {
            super::error::AdminError::bad_request(
                format!("invalid_{name}"),
                format!("`{name}` must be an RFC 3339 timestamp"),
            )
            .with_field(name.to_string())
        })
    })
    .transpose()
}

/// `#[serde(serialize_with = "...")]` functions that render an instant field in the one format.
pub(crate) mod ser {
    use chrono::{DateTime, Utc};
    use serde::Serializer;

    pub(crate) fn dt<S: Serializer>(t: &DateTime<Utc>, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&super::rfc3339(*t))
    }

    pub(crate) fn opt<S: Serializer>(t: &Option<DateTime<Utc>>, s: S) -> Result<S::Ok, S::Error> {
        match t {
            Some(t) => s.serialize_str(&super::rfc3339(*t)),
            None => s.serialize_none(),
        }
    }
}

/// The instant keys of the run and tool-call views (shared with the owner routes, whose serialization keeps its old precision until
/// cycle D).
pub(crate) const RUN_INSTANTS: &[&str] = &["created_at", "started_at", "ended_at", "deadline_at"];
/// The instant keys of an approval view.
pub(crate) const APPROVAL_INSTANTS: &[&str] = &["created_at", "expires_at", "decided_at"];
/// The instant keys of a user resource.
pub(crate) const USER_INSTANTS: &[&str] = &["created_at", "status_changed_at"];

/// Rewrites the TOP-LEVEL members of `v` named in `keys` (an allow-list the view owns) to [`rfc3339`], for objects built by code shared
/// with main routes. Nothing else is read or changed: a nested object, an array, and above all anything model-, tool- or caller-controlled
/// (`arguments`, `result`, `task`) stays byte-identical even when it holds a key of the same name.
pub(crate) fn instants(v: &mut Value, keys: &[&str]) {
    let Some(m) = v.as_object_mut() else { return };
    for k in keys {
        if let Some(Value::String(s)) = m.get_mut(*k) {
            if let Ok(t) = DateTime::parse_from_rfc3339(s) {
                *s = rfc3339(t.with_timezone(&Utc));
            }
        }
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
    fn instants_rewrites_only_the_listed_top_level_keys() {
        let mut v = json!({
            "created_at": "2026-12-06T09:30:00.123456+00:00",
            "note": "2026-12-06T09:30:00+00:00",
            "started_at": null,
            "task": "2026-12-06T09:30:00+00:00",
            "arguments": {"created_at": "2026-12-06T09:30:00+00:00", "x": [{"expires_at": "2026-12-06T09:30:00+00:00"}]},
            "result": {"decided_at": "2026-12-06T09:30:00+00:00"},
            "agent_run": {"created_at": "2026-12-06T09:30:00+00:00"},
        });
        let before = v.clone();
        instants(&mut v, APPROVAL_INSTANTS);
        assert_eq!(v["created_at"], "2026-12-06T09:30:00.123Z");
        // Everything that is not a listed top-level key is byte-identical, whatever it is named.
        for k in [
            "note",
            "started_at",
            "task",
            "arguments",
            "result",
            "agent_run",
        ] {
            assert_eq!(v[k], before[k], "{k}");
        }
        assert_eq!(
            serde_json::to_string(&v["arguments"]).unwrap(),
            serde_json::to_string(&before["arguments"]).unwrap()
        );
    }
}

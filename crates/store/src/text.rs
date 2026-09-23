//! NUL-byte handling shared by every store function that binds
//! attacker- or model-supplied text to a `TEXT` or `jsonb` column.
//! PostgreSQL rejects the NUL character (U+0000) outright in both column
//! kinds at INSERT time ("unsupported Unicode escape sequence" for
//! `jsonb`, `invalid byte sequence for encoding "UTF8": 0x00` for `TEXT`),
//! which loses the ENTIRE value, not just the offending character. Content
//! this crate stores that can legitimately contain one: a tool result or
//! user message (`conversation::append_message`), a conversation summary
//! (`conversation::insert_summary_if_newer`), a scheduled turn's payload
//! (`schedule::create_schedule` -- model-supplied, per its own doc
//! comment), and an OIDC `provider`/`subject` pair (`identity::
//! resolve_or_provision_oidc` -- narrower trust boundary since it comes
//! from a verified token, but the same failure). Every one of those call
//! sites scrubs through the functions here rather than reimplementing the
//! same substitution, so there is exactly one definition of what
//! "scrubbed" means.

use std::borrow::Cow;

/// `true` iff `v` contains a NUL byte anywhere in its string content --
/// object values, array items, or keys. A cheap, non-allocating scan so a
/// caller that mostly sees clean input (the common case) can skip
/// `scrub_nul`'s owned clone entirely.
pub(crate) fn contains_nul(v: &serde_json::Value) -> bool {
    match v {
        serde_json::Value::String(s) => s.contains('\u{0}'),
        serde_json::Value::Array(items) => items.iter().any(contains_nul),
        serde_json::Value::Object(map) => map
            .iter()
            .any(|(k, val)| k.contains('\u{0}') || contains_nul(val)),
        _ => false,
    }
}

/// Replaces every U+0000 in `v`'s string content -- object values, array
/// items, and (trivially) keys, since a jsonb value can nest a tool
/// result's own arbitrary JSON arbitrarily deep -- with U+FFFD, the
/// standard Unicode replacement character. U+FFFD, not a silent drop: the
/// substitution stays visible in the stored data instead of reading as if
/// the NUL was never there.
pub(crate) fn scrub_nul(v: &mut serde_json::Value) {
    match v {
        serde_json::Value::String(s) => {
            if s.contains('\u{0}') {
                *s = s.replace('\u{0}', "\u{FFFD}");
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                scrub_nul(item);
            }
        }
        serde_json::Value::Object(map) => {
            // `serde_json::Map` gives no in-place key mutation, so rebuild
            // it -- a key containing a NUL (unusual, but not impossible for
            // model- or tool-supplied JSON) must be scrubbed too.
            let scrubbed: serde_json::Map<String, serde_json::Value> = std::mem::take(map)
                .into_iter()
                .map(|(mut k, mut val)| {
                    if k.contains('\u{0}') {
                        k = k.replace('\u{0}', "\u{FFFD}");
                    }
                    scrub_nul(&mut val);
                    (k, val)
                })
                .collect();
            *map = scrubbed;
        }
        _ => {}
    }
}

/// Same reasoning as `scrub_nul` above, for a plain TEXT column instead of
/// a jsonb tree. Borrows unchanged when there is nothing to scrub, so the
/// common case allocates nothing extra.
pub(crate) fn scrub_nul_str(s: &str) -> Cow<'_, str> {
    if s.contains('\u{0}') {
        Cow::Owned(s.replace('\u{0}', "\u{FFFD}"))
    } else {
        Cow::Borrowed(s)
    }
}

#[cfg(test)]
mod tests {
    use super::{contains_nul, scrub_nul, scrub_nul_str};

    #[test]
    fn scrub_nul_replaces_a_top_level_string() {
        let mut v = serde_json::json!("bad\u{0}data");
        scrub_nul(&mut v);
        assert_eq!(v, serde_json::json!("bad\u{FFFD}data"));
    }

    #[test]
    fn scrub_nul_replaces_nested_object_values_array_items_and_keys() {
        let mut v = serde_json::json!({
            "a\u{0}b": "one\u{0}two",
            "list": ["x\u{0}y", {"nested": "z\u{0}"}],
            "clean": "untouched",
        });
        scrub_nul(&mut v);
        assert_eq!(
            v,
            serde_json::json!({
                "a\u{FFFD}b": "one\u{FFFD}two",
                "list": ["x\u{FFFD}y", {"nested": "z\u{FFFD}"}],
                "clean": "untouched",
            })
        );
    }

    #[test]
    fn scrub_nul_leaves_a_value_with_no_nul_byte_identical() {
        let original = serde_json::json!({
            "type": "tool_result",
            "content": "ordinary text, nothing to scrub",
            "nested": {"list": [1, 2, "three"], "flag": true, "absent": null},
        });
        let mut v = original.clone();
        scrub_nul(&mut v);
        assert_eq!(
            v, original,
            "no NUL byte anywhere -- must round-trip identical"
        );
    }

    #[test]
    fn scrub_nul_str_replaces_and_leaves_clean_text_borrowed() {
        assert_eq!(scrub_nul_str("bad\u{0}data").as_ref(), "bad\u{FFFD}data");
        let clean = "nothing to scrub here";
        assert!(matches!(
            scrub_nul_str(clean),
            std::borrow::Cow::Borrowed(s) if s == clean
        ));
    }

    #[test]
    fn contains_nul_finds_a_top_level_nul() {
        assert!(contains_nul(&serde_json::json!("bad\u{0}data")));
        assert!(!contains_nul(&serde_json::json!("clean")));
    }

    #[test]
    fn contains_nul_finds_a_nested_nul_in_an_object_array_or_key() {
        assert!(contains_nul(
            &serde_json::json!({"clean": "fine", "list": ["ok", "deep\u{0}nul"]})
        ));
        assert!(contains_nul(&serde_json::json!({"a\u{0}b": "fine"})));
        assert!(!contains_nul(
            &serde_json::json!({"clean": "fine", "list": ["ok", "still ok"], "n": 1, "b": true})
        ));
    }
}

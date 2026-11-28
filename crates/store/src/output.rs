//! Per-channel-instance output settings (migration 0085, docs/specs/2026-11-27-v2-channel-output.md O2): the operator's cap on
//! how much of a turn's output an adapter may receive. Stored as the `channel_instance.output` JSONB object.

use sqlx::PgPool;

/// How much of a turn's text is delivered. Ordered by exposure: `Narrated` > `Final` > `Summary` (see [`ReplyLevel::exposure`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplyLevel {
    Narrated,
    Final,
    Summary,
}

impl ReplyLevel {
    /// What the level exposes: higher = more. Explicit, never by declaration order or enum number.
    pub fn exposure(self) -> u8 {
        match self {
            Self::Narrated => 2,
            Self::Final => 1,
            Self::Summary => 0,
        }
    }

    /// The less exposing of the two.
    pub fn lower(self, other: Self) -> Self {
        if other.exposure() < self.exposure() {
            other
        } else {
            self
        }
    }
}

/// How much tool activity is reported. Ordered `None` < `Status` < `Detail`.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ToolLevel {
    None,
    Status,
    Detail,
}

/// Whether the model's thinking may be streamed to the adapter. `None` < `Stream`.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingLevel {
    None,
    Stream,
}

/// The `output` object with every default applied. Serialises as the full eight-key object.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub struct OutputSettings {
    /// The most the instance may deliver (default `narrated`).
    pub reply_max: ReplyLevel,
    /// What a session that declares nothing gets (default = `reply_max`; never above it).
    pub reply_default: ReplyLevel,
    /// The most tool activity the instance may report (default `none`).
    pub tool_activity_max: ToolLevel,
    /// Whether `detail` tool activity is allowed in conversations not recorded as direct (default false).
    pub detail_in_groups: bool,
    /// Whether the model's thinking may be streamed to the adapter (default `none`).
    pub thinking_max: ThinkingLevel,
    /// Whether thinking may be streamed in conversations not recorded as direct (default false).
    pub thinking_in_groups: bool,
    /// Whether the live activity view may show tool-call detail (default false).
    pub activity_detail: bool,
    /// Whether the live activity view may list conversation members (default false).
    pub activity_members: bool,
}

impl Default for OutputSettings {
    fn default() -> Self {
        Self {
            reply_max: ReplyLevel::Narrated,
            reply_default: ReplyLevel::Narrated,
            tool_activity_max: ToolLevel::None,
            detail_in_groups: false,
            thinking_max: ThinkingLevel::None,
            thinking_in_groups: false,
            activity_detail: false,
            activity_members: false,
        }
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawOutput {
    reply_max: Option<ReplyLevel>,
    reply_default: Option<ReplyLevel>,
    tool_activity_max: Option<ToolLevel>,
    detail_in_groups: Option<bool>,
    thinking_max: Option<ThinkingLevel>,
    thinking_in_groups: Option<bool>,
    activity_detail: Option<bool>,
    activity_members: Option<bool>,
}

impl OutputSettings {
    /// Strict parse of a submitted `output` object, applying defaults. Unknown keys, out-of-enum values and a `reply_default`
    /// above `reply_max` are errors. The stored column is read by [`OutputSettings::from_stored`] instead.
    fn parse_request(value: &serde_json::Value) -> anyhow::Result<Self> {
        let raw: RawOutput = serde_json::from_value(value.clone())?;
        let reply_max = raw.reply_max.unwrap_or(ReplyLevel::Narrated);
        let wanted = raw.reply_default.unwrap_or(reply_max);
        if wanted.exposure() > reply_max.exposure() {
            anyhow::bail!("reply_default must not expose more than reply_max");
        }
        Ok(Self {
            reply_max,
            reply_default: wanted.lower(reply_max),
            tool_activity_max: raw.tool_activity_max.unwrap_or(ToolLevel::None),
            detail_in_groups: raw.detail_in_groups.unwrap_or(false),
            thinking_max: raw.thinking_max.unwrap_or(ThinkingLevel::None),
            thinking_in_groups: raw.thinking_in_groups.unwrap_or(false),
            activity_detail: raw.activity_detail.unwrap_or(false),
            activity_members: raw.activity_members.unwrap_or(false),
        })
    }

    /// Parses an operator-submitted object (admin PUT): strict, `reply_default` above `reply_max` is an error.
    pub fn from_request(value: &serde_json::Value) -> anyhow::Result<Self> {
        Self::parse_request(value)
    }

    /// Parses the stored column, FAILING CLOSED (distinct from the strict request parse): unknown keys are ignored (a newer
    /// coordinator may have written them); per field, an absent key takes its default (so `{}` is today's behaviour) but a
    /// present value this build does not understand takes the most restrictive value: `reply_max` / `reply_default` ->
    /// `summary`, `tool_activity_max` -> `none`, `detail_in_groups` -> `false`, `thinking_max` -> `none`, `thinking_in_groups` -> `false`, `activity_detail` / `activity_members` -> `false`.
    /// A non-object value reads as the most restrictive settings (summary, summary, none, false, none, false, false, false). Anything not understood is logged at error. `reply_default` is clamped to
    /// `reply_max`. The admin route cannot write such values, so this only matters after a manual edit or a downgrade.
    pub fn from_stored(value: &serde_json::Value) -> Self {
        let restrictive = Self {
            reply_max: ReplyLevel::Summary,
            reply_default: ReplyLevel::Summary,
            tool_activity_max: ToolLevel::None,
            detail_in_groups: false,
            thinking_max: ThinkingLevel::None,
            thinking_in_groups: false,
            activity_detail: false,
            activity_members: false,
        };
        let Some(obj) = value.as_object() else {
            tracing::error!(
                "channel_instance.output is not an object; using the most restrictive settings"
            );
            return restrictive;
        };
        let mut bad = false;
        let level = |key: &str, default: ReplyLevel, bad: &mut bool| match obj.get(key) {
            None => default,
            Some(v) => serde_json::from_value::<ReplyLevel>(v.clone()).unwrap_or_else(|_| {
                *bad = true;
                ReplyLevel::Summary
            }),
        };
        let reply_max = level("reply_max", ReplyLevel::Narrated, &mut bad);
        let reply_default = level("reply_default", reply_max, &mut bad).lower(reply_max);
        let tool_activity_max = match obj.get("tool_activity_max") {
            None => ToolLevel::None,
            Some(v) => serde_json::from_value::<ToolLevel>(v.clone()).unwrap_or_else(|_| {
                bad = true;
                ToolLevel::None
            }),
        };
        let detail_in_groups = match obj.get("detail_in_groups") {
            None => false,
            Some(v) => v.as_bool().unwrap_or_else(|| {
                bad = true;
                false
            }),
        };
        let thinking_max = match obj.get("thinking_max") {
            None => ThinkingLevel::None,
            Some(v) => serde_json::from_value::<ThinkingLevel>(v.clone()).unwrap_or_else(|_| {
                bad = true;
                ThinkingLevel::None
            }),
        };
        let thinking_in_groups = match obj.get("thinking_in_groups") {
            None => false,
            Some(v) => v.as_bool().unwrap_or_else(|| {
                bad = true;
                false
            }),
        };
        let activity_detail = match obj.get("activity_detail") {
            None => false,
            Some(v) => v.as_bool().unwrap_or_else(|| {
                bad = true;
                false
            }),
        };
        let activity_members = match obj.get("activity_members") {
            None => false,
            Some(v) => v.as_bool().unwrap_or_else(|| {
                bad = true;
                false
            }),
        };
        if bad {
            tracing::error!("channel_instance.output holds a value this build does not understand; failing closed for that field");
        }
        Self {
            reply_max,
            reply_default,
            tool_activity_max,
            detail_in_groups,
            thinking_max,
            thinking_in_groups,
            activity_detail,
            activity_members,
        }
    }

    /// The JSON written to the column (all eight keys).
    pub fn to_value(&self) -> serde_json::Value {
        serde_json::to_value(self).expect("OutputSettings serialises")
    }
}

/// The instance's output settings; an unknown instance reads as the defaults; a stored value is read fail-closed (see
/// [`OutputSettings::from_stored`], which fails closed). A database error is an `Err`.
pub async fn channel_instance_output(
    pool: &PgPool,
    instance: &str,
) -> anyhow::Result<OutputSettings> {
    let row: Option<serde_json::Value> =
        sqlx::query_scalar("SELECT output FROM channel_instance WHERE id = $1")
            .bind(instance)
            .fetch_optional(pool)
            .await?;
    Ok(row
        .map(|v| OutputSettings::from_stored(&v))
        .unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn empty_object_is_the_defaults() {
        let s = OutputSettings::from_request(&json!({})).unwrap();
        assert_eq!(s, OutputSettings::default());
        assert_eq!(OutputSettings::from_stored(&json!({})), s);
    }

    #[test]
    fn reply_default_follows_reply_max_and_cannot_exceed_it() {
        let s = OutputSettings::from_request(&json!({"reply_max": "final"})).unwrap();
        assert_eq!(
            (s.reply_max, s.reply_default),
            (ReplyLevel::Final, ReplyLevel::Final)
        );
        assert!(OutputSettings::from_request(
            &json!({"reply_max": "final", "reply_default": "narrated"})
        )
        .is_err());
        let ok = OutputSettings::from_request(
            &json!({"reply_max": "narrated", "reply_default": "summary"}),
        )
        .unwrap();
        assert_eq!(ok.reply_default, ReplyLevel::Summary);
        // the stored path clamps instead of erroring
        let c = OutputSettings::from_stored(
            &json!({"reply_max": "summary", "reply_default": "narrated"}),
        );
        assert_eq!(
            (c.reply_max, c.reply_default),
            (ReplyLevel::Summary, ReplyLevel::Summary)
        );
    }

    #[test]
    fn requests_are_strict() {
        assert!(OutputSettings::from_request(&json!({"bogus": 1})).is_err());
        assert!(OutputSettings::from_request(&json!({"reply_max": "all"})).is_err());
        assert!(OutputSettings::from_request(&json!("x")).is_err());
    }

    #[test]
    fn stored_values_fail_closed_and_tolerate_unknown_keys() {
        let most = OutputSettings {
            reply_max: ReplyLevel::Summary,
            reply_default: ReplyLevel::Summary,
            tool_activity_max: ToolLevel::None,
            detail_in_groups: false,
            thinking_max: ThinkingLevel::None,
            thinking_in_groups: false,
            activity_detail: false,
            activity_members: false,
        };
        // unknown key ignored, known value kept
        let s = OutputSettings::from_stored(&json!({"reply_max": "summary", "new_key": 1}));
        assert_eq!(
            (s.reply_max, s.reply_default),
            (ReplyLevel::Summary, ReplyLevel::Summary)
        );
        // an unknown level fails closed
        assert_eq!(
            OutputSettings::from_stored(&json!({"reply_max": "future_level"})),
            most
        );
        let s = OutputSettings::from_stored(&json!({"reply_default": 7}));
        assert_eq!(
            (s.reply_max, s.reply_default),
            (ReplyLevel::Narrated, ReplyLevel::Summary)
        );
        let s = OutputSettings::from_stored(
            &json!({"tool_activity_max": "everything", "detail_in_groups": "yes"}),
        );
        assert_eq!(
            (s.tool_activity_max, s.detail_in_groups),
            (ToolLevel::None, false)
        );
        // non-objects are the most restrictive
        for v in [json!(null), json!("x"), json!(3), json!([])] {
            assert_eq!(OutputSettings::from_stored(&v), most, "{v}");
        }
        // {} is today's behaviour
        assert_eq!(
            OutputSettings::from_stored(&json!({})),
            OutputSettings::default()
        );
    }

    #[test]
    fn exposure_rank_and_lower() {
        use ReplyLevel::*;
        assert_eq!(Narrated.lower(Final), Final);
        assert_eq!(Final.lower(Narrated), Final);
        assert_eq!(Summary.lower(Final), Summary);
        assert_eq!(Final.lower(Final), Final);
        assert!(ToolLevel::Detail > ToolLevel::Status && ToolLevel::Status > ToolLevel::None);
    }

    #[test]
    fn value_round_trips_with_all_keys() {
        let s = OutputSettings::from_request(
            &json!({"tool_activity_max": "detail", "detail_in_groups": true}),
        )
        .unwrap();
        assert_eq!(
            s.to_value(),
            json!({"reply_max": "narrated", "reply_default": "narrated", "tool_activity_max": "detail", "detail_in_groups": true, "thinking_max": "none", "thinking_in_groups": false, "activity_detail": false, "activity_members": false})
        );
        assert_eq!(OutputSettings::from_stored(&s.to_value()), s);
    }

    #[test]
    fn thinking_keys_parse_strictly_and_fail_closed_when_stored() {
        let s = OutputSettings::from_request(
            &json!({"thinking_max": "stream", "thinking_in_groups": true}),
        )
        .unwrap();
        assert_eq!(
            (s.thinking_max, s.thinking_in_groups),
            (ThinkingLevel::Stream, true)
        );
        assert_eq!(OutputSettings::from_stored(&s.to_value()), s);
        assert!(OutputSettings::from_request(&json!({"thinking_max": "all"})).is_err());
        assert!(OutputSettings::from_request(&json!({"thinking_max": 1})).is_err());
        assert!(OutputSettings::from_request(&json!({"thinking_in_groups": "yes"})).is_err());
        // stored: unknown or mistyped fails closed per field; the other fields are kept
        let t = OutputSettings::from_stored(
            &json!({"thinking_max": "future", "thinking_in_groups": "yes", "reply_max": "final"}),
        );
        assert_eq!(
            (t.thinking_max, t.thinking_in_groups, t.reply_max),
            (ThinkingLevel::None, false, ReplyLevel::Final)
        );
        // absent keys are the defaults, so an old stored object is unchanged
        let old = OutputSettings::from_stored(
            &json!({"reply_max": "final", "tool_activity_max": "status"}),
        );
        assert_eq!(
            (old.thinking_max, old.thinking_in_groups),
            (ThinkingLevel::None, false)
        );
        assert!(ThinkingLevel::Stream > ThinkingLevel::None);
    }

    #[test]
    fn activity_keys_default_false() {
        let d = OutputSettings::from_request(&json!({})).unwrap();
        assert_eq!(d, OutputSettings::default());
        assert!(!d.activity_detail && !d.activity_members);
        let s = OutputSettings::from_stored(&json!({}));
        assert_eq!(s, d);
        assert!(!s.activity_detail && !s.activity_members);
    }

    #[test]
    fn request_requires_booleans() {
        assert!(OutputSettings::from_request(&json!({"activity_detail": "yes"})).is_err());
        assert!(OutputSettings::from_request(&json!({"activity_members": 1})).is_err());
        assert!(OutputSettings::from_request(&json!({"activity_bogus": true})).is_err());
        let s = OutputSettings::from_request(
            &json!({"activity_detail": true, "activity_members": true}),
        )
        .unwrap();
        assert!(s.activity_detail && s.activity_members);
    }

    #[test]
    fn stored_non_boolean_is_false() {
        let s = OutputSettings::from_stored(
            &json!({"activity_detail": "yes", "activity_members": null, "reply_max": "final"}),
        );
        assert!(!s.activity_detail && !s.activity_members);
        assert_eq!(s.reply_max, ReplyLevel::Final);
        let t = OutputSettings::from_stored(&json!({"activity_detail": true}));
        assert!(t.activity_detail && !t.activity_members);
        let r = OutputSettings::from_stored(&json!("x"));
        assert_eq!(r.reply_max, ReplyLevel::Summary);
        assert!(!r.activity_detail && !r.activity_members);
    }

    #[test]
    fn to_value_has_eight_keys() {
        let v = OutputSettings::default().to_value();
        assert_eq!(v.as_object().unwrap().len(), 8);
        assert_eq!(v["activity_detail"], json!(false));
        assert_eq!(v["activity_members"], json!(false));
    }
}

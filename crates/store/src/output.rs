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
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolLevel {
    None,
    Status,
    Detail,
}

/// The `output` object with every default applied. Serialises as the full four-key object.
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
}

impl Default for OutputSettings {
    fn default() -> Self {
        Self {
            reply_max: ReplyLevel::Narrated,
            reply_default: ReplyLevel::Narrated,
            tool_activity_max: ToolLevel::None,
            detail_in_groups: false,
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
}

impl OutputSettings {
    /// Parses a stored or submitted `output` object, applying defaults. Unknown keys and out-of-enum values are an error.
    /// A `reply_default` above `reply_max` is an error here only when `strict` (the admin route); the stored-value path
    /// clamps it to `reply_max` instead (see [`OutputSettings::from_stored`]).
    fn parse(value: &serde_json::Value, strict: bool) -> anyhow::Result<Self> {
        let raw: RawOutput = serde_json::from_value(value.clone())?;
        let reply_max = raw.reply_max.unwrap_or(ReplyLevel::Narrated);
        let wanted = raw.reply_default.unwrap_or(reply_max);
        if strict && wanted.exposure() > reply_max.exposure() {
            anyhow::bail!("reply_default must not expose more than reply_max");
        }
        Ok(Self {
            reply_max,
            reply_default: wanted.lower(reply_max),
            tool_activity_max: raw.tool_activity_max.unwrap_or(ToolLevel::None),
            detail_in_groups: raw.detail_in_groups.unwrap_or(false),
        })
    }

    /// Parses an operator-submitted object (admin PUT): strict, `reply_default` above `reply_max` is an error.
    pub fn from_request(value: &serde_json::Value) -> anyhow::Result<Self> {
        Self::parse(value, true)
    }

    /// Parses the stored column. A malformed value cannot be written through the admin route, so this is defensive: it logs at
    /// error and falls back to the defaults (`{}`, today's behaviour), never to an error that would fail a turn. A
    /// `reply_default` above `reply_max` (only possible by editing the column) is clamped to `reply_max`.
    pub fn from_stored(value: &serde_json::Value) -> Self {
        match Self::parse(value, false) {
            Ok(s) => s,
            Err(e) => {
                tracing::error!(error = %e, "unparseable channel_instance.output; using the defaults (today's behaviour)");
                Self::default()
            }
        }
    }

    /// The JSON written to the column (all four keys).
    pub fn to_value(&self) -> serde_json::Value {
        serde_json::to_value(self).expect("OutputSettings serialises")
    }
}

/// The instance's output settings; an unknown instance or an unparseable value reads as the defaults (see
/// [`OutputSettings::from_stored`]). A database error is an `Err`.
pub async fn channel_instance_output(pool: &PgPool, instance: &str) -> anyhow::Result<OutputSettings> {
    let row: Option<serde_json::Value> =
        sqlx::query_scalar("SELECT output FROM channel_instance WHERE id = $1")
            .bind(instance)
            .fetch_optional(pool)
            .await?;
    Ok(row.map(|v| OutputSettings::from_stored(&v)).unwrap_or_default())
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
        assert_eq!((s.reply_max, s.reply_default), (ReplyLevel::Final, ReplyLevel::Final));
        assert!(OutputSettings::from_request(&json!({"reply_max": "final", "reply_default": "narrated"})).is_err());
        let ok = OutputSettings::from_request(&json!({"reply_max": "narrated", "reply_default": "summary"})).unwrap();
        assert_eq!(ok.reply_default, ReplyLevel::Summary);
        // the stored path clamps instead of erroring
        let c = OutputSettings::from_stored(&json!({"reply_max": "summary", "reply_default": "narrated"}));
        assert_eq!((c.reply_max, c.reply_default), (ReplyLevel::Summary, ReplyLevel::Summary));
    }

    #[test]
    fn unknown_keys_and_values_are_errors_and_stored_garbage_reads_as_defaults() {
        assert!(OutputSettings::from_request(&json!({"bogus": 1})).is_err());
        assert!(OutputSettings::from_request(&json!({"reply_max": "all"})).is_err());
        assert!(OutputSettings::from_request(&json!("x")).is_err());
        assert_eq!(OutputSettings::from_stored(&json!({"reply_max": "all"})), OutputSettings::default());
        assert_eq!(OutputSettings::from_stored(&json!(null)), OutputSettings::default());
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
        let s = OutputSettings::from_request(&json!({"tool_activity_max": "detail", "detail_in_groups": true})).unwrap();
        assert_eq!(
            s.to_value(),
            json!({"reply_max": "narrated", "reply_default": "narrated", "tool_activity_max": "detail", "detail_in_groups": true})
        );
        assert_eq!(OutputSettings::from_stored(&s.to_value()), s);
    }
}

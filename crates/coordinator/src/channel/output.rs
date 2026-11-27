//! Effective channel output (docs/specs/2026-11-27-v2-channel-output.md, O3, O4, O4a): what a turn may deliver, from the
//! operator's caps on the instance (`kubeclaw_store::OutputSettings`) and what the session's adapter declared in `Features`.

use kubeclaw_proto::channel::{
    Features, ReplyMode, ThinkingLevel as DeclaredThinking, ToolActivityLevel,
};
use kubeclaw_store::{OutputSettings, ReplyLevel, ThinkingLevel, ToolLevel, Verification};

use super::registry::{ConnectionRegistry, SessionId};

/// The values in force for one turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EffectiveOutput {
    /// What the turn delivers.
    pub reply: ReplyLevel,
    /// The operator's `reply_max` (O4a), never the effective reply: the summary input rule and the summary fallback use it.
    pub reply_ceiling: ReplyLevel,
    /// The tool activity level to report (after every clamp).
    pub tool_activity: ToolLevel,
    /// Whether thinking frames are sent (T6). Always `false` out of [`effective_output`]; the turn layer sets it from
    /// [`effective_thinking`] once it knows the verification and the conversation kind.
    pub thinking: bool,
}

/// A declared `Features.thinking` number: unknown numbers read as none (T6).
pub(crate) fn declared_thinking(raw: i32) -> ThinkingLevel {
    match DeclaredThinking::try_from(raw) {
        Ok(DeclaredThinking::ThinkingStream) => ThinkingLevel::Stream,
        Ok(DeclaredThinking::ThinkingUnspecified) | Err(_) => ThinkingLevel::None,
    }
}

/// T6, pure: thinking frames are sent only when the adapter declared STREAM AND the operator's `thinking_max` is `stream` AND the
/// instance's verification is not `none` AND (the conversation is recorded as DIRECT OR `thinking_in_groups`) AND the turn is not
/// covered by a reply hook. Independent of the reply mode.
pub fn effective_thinking(
    settings: &OutputSettings,
    declared_thinking_level: i32,
    verification: Verification,
    conversation_is_direct: bool,
    covered: bool,
) -> bool {
    declared_thinking(declared_thinking_level) == ThinkingLevel::Stream
        && settings.thinking_max == ThinkingLevel::Stream
        && verification != Verification::None
        && (conversation_is_direct || settings.thinking_in_groups)
        && !covered
}

/// A declared `Features.reply_mode` number: `None` for UNSPECIFIED and for every number this build does not know (O3).
fn declared_reply(raw: i32) -> Option<ReplyLevel> {
    match ReplyMode::try_from(raw) {
        Ok(ReplyMode::Narrated) => Some(ReplyLevel::Narrated),
        Ok(ReplyMode::Final) => Some(ReplyLevel::Final),
        Ok(ReplyMode::Summary) => Some(ReplyLevel::Summary),
        Ok(ReplyMode::Unspecified) | Err(_) => None,
    }
}

/// A declared `Features.tool_activity` number: unknown numbers read as none (O3).
pub(crate) fn declared_tool(raw: i32) -> ToolLevel {
    match ToolActivityLevel::try_from(raw) {
        Ok(ToolActivityLevel::ToolActivityStatus) => ToolLevel::Status,
        Ok(ToolActivityLevel::ToolActivityDetail) => ToolLevel::Detail,
        Ok(ToolActivityLevel::ToolActivityUnspecified) | Err(_) => ToolLevel::None,
    }
}

/// O4, pure. `reply` = the instance's `reply_default` when nothing (or nothing known) was declared, else the lower by exposure
/// rank (narrated > final > summary) of the declared mode and `reply_max`. `tool_activity` = min(declared, `tool_activity_max`),
/// then `detail` drops to `status` when the instance's verification is `none`, or the conversation is not recorded as DIRECT and
/// `detail_in_groups` is false, or the turn is `covered` by a reply hook.
pub fn effective_output(
    settings: &OutputSettings,
    declared_reply_mode: i32,
    declared_tool_activity: i32,
    verification: Verification,
    conversation_is_direct: bool,
    covered: bool,
) -> EffectiveOutput {
    let reply = match declared_reply(declared_reply_mode) {
        None => settings.reply_default,
        Some(d) => d.lower(settings.reply_max),
    };
    let mut tool_activity = declared_tool(declared_tool_activity).min(settings.tool_activity_max);
    if tool_activity == ToolLevel::Detail
        && (verification == Verification::None
            || (!conversation_is_direct && !settings.detail_in_groups)
            || covered)
    {
        tool_activity = ToolLevel::Status;
    }
    EffectiveOutput {
        reply,
        reply_ceiling: settings.reply_max,
        tool_activity,
        thinking: false,
    }
}

/// Only the effective REPLY level of a declaration (what `History` needs): the tool-activity, verification, group and cover
/// clamps do not apply to it.
pub fn effective_reply_only(settings: &OutputSettings, declared_reply_mode: i32) -> ReplyLevel {
    effective_output(
        settings,
        declared_reply_mode,
        0,
        Verification::None,
        true,
        false,
    )
    .reply
}

/// The `Features` echoed at Register (informational; per-turn values are authoritative): the effective values for a DIRECT,
/// uncovered conversation. To keep frames byte-identical for an adapter that declared nothing on an instance with default
/// settings, a declared UNSPECIFIED reply mode that resolves to NARRATED stays UNSPECIFIED (tool activity none is already 0).
pub fn echo_features(
    declared: Features,
    settings: &OutputSettings,
    verification: Verification,
) -> Features {
    let e = effective_output(
        settings,
        declared.reply_mode,
        declared.tool_activity,
        verification,
        true,
        false,
    );
    let reply_mode =
        if declared_reply(declared.reply_mode).is_none() && e.reply == ReplyLevel::Narrated {
            ReplyMode::Unspecified
        } else {
            match e.reply {
                ReplyLevel::Narrated => ReplyMode::Narrated,
                ReplyLevel::Final => ReplyMode::Final,
                ReplyLevel::Summary => ReplyMode::Summary,
            }
        };
    let tool_activity = match e.tool_activity {
        ToolLevel::None => ToolActivityLevel::ToolActivityUnspecified,
        ToolLevel::Status => ToolActivityLevel::ToolActivityStatus,
        ToolLevel::Detail => ToolActivityLevel::ToolActivityDetail,
    };
    let thinking = if effective_thinking(settings, declared.thinking, verification, true, false) {
        DeclaredThinking::ThinkingStream
    } else {
        DeclaredThinking::ThinkingUnspecified
    };
    Features {
        reply_mode: reply_mode as i32,
        tool_activity: tool_activity as i32,
        thinking: thinking as i32,
        ..declared
    }
}

/// The per-turn resolver the turn layer calls ONCE per turn (and `History` once per request): the instance's CURRENT output
/// settings (read from the database, not cached, so an operator edit applies to the next turn) and the declared `Features` of
/// the turn's pinned session when it is live, else of the instance's current session; no session at all reads as
/// `Features::default()` (nothing declared). The caller then computes `effective_output(&settings, features.reply_mode,
/// features.tool_activity, verification, conversation_is_direct, covered)` with the per-turn facts it alone knows (the
/// conversation's recorded kind and whether a reply hook covers the turn). `Err` is a database failure: the turn layer must
/// treat it as a setup failure, not fall back to a default.
pub async fn turn_output(
    pool: &sqlx::PgPool,
    registry: &ConnectionRegistry,
    instance: &str,
    session: Option<SessionId>,
) -> anyhow::Result<(OutputSettings, Features)> {
    let settings = kubeclaw_store::channel_instance_output(pool, instance).await?;
    let features = registry.features_for(instance, session).unwrap_or_default();
    Ok((settings, features))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ReplyLevel::*;

    fn s(max: ReplyLevel, default: ReplyLevel, tool: ToolLevel, groups: bool) -> OutputSettings {
        OutputSettings {
            reply_max: max,
            reply_default: default,
            tool_activity_max: tool,
            detail_in_groups: groups,
            ..Default::default()
        }
    }
    const NARR: i32 = ReplyMode::Narrated as i32;
    const FIN: i32 = ReplyMode::Final as i32;
    const SUM: i32 = ReplyMode::Summary as i32;
    const ST: i32 = ToolActivityLevel::ToolActivityStatus as i32;
    const DE: i32 = ToolActivityLevel::ToolActivityDetail as i32;
    const V: Verification = Verification::AdapterAttested;

    fn eff(set: &OutputSettings, r: i32, t: i32) -> EffectiveOutput {
        effective_output(set, r, t, V, true, false)
    }

    #[test]
    fn defaults_with_nothing_declared_are_todays_behaviour() {
        let e = eff(&OutputSettings::default(), 0, 0);
        assert_eq!(
            e,
            EffectiveOutput {
                reply: Narrated,
                reply_ceiling: Narrated,
                tool_activity: ToolLevel::None,
                thinking: false
            }
        );
    }

    #[test]
    fn reply_is_the_lower_of_declared_and_max_by_exposure() {
        let cases = [
            (Narrated, NARR, Narrated),
            (Narrated, FIN, Final),
            (Narrated, SUM, Summary),
            (Final, NARR, Final),
            (Final, FIN, Final),
            (Final, SUM, Summary),
            (Summary, NARR, Summary),
            (Summary, FIN, Summary),
            (Summary, SUM, Summary),
        ];
        for (max, declared, want) in cases {
            let e = eff(&s(max, max, ToolLevel::None, false), declared, 0);
            assert_eq!(e.reply, want, "max {max:?} declared {declared}");
            assert_eq!(e.reply_ceiling, max);
        }
    }

    #[test]
    fn undeclared_uses_reply_default_and_unknown_numbers_read_as_unspecified() {
        let set = s(Narrated, Summary, ToolLevel::Detail, true);
        assert_eq!(eff(&set, 0, 0).reply, Summary);
        assert_eq!(eff(&set, 99, 0).reply, Summary, "unknown number");
        assert_eq!(eff(&set, -1, 0).reply, Summary);
        assert_eq!(eff(&set, 99, 99).tool_activity, ToolLevel::None);
        // a declared mode wins over the default (still capped by max)
        assert_eq!(eff(&set, NARR, 0).reply, Narrated);
        assert_eq!(eff(&set, FIN, 0).reply, Final);
    }

    #[test]
    fn tool_activity_is_the_min_of_declared_and_max() {
        for (max, declared, want) in [
            (ToolLevel::None, DE, ToolLevel::None),
            (ToolLevel::Status, DE, ToolLevel::Status),
            (ToolLevel::Status, ST, ToolLevel::Status),
            (ToolLevel::Detail, ST, ToolLevel::Status),
            (ToolLevel::Detail, DE, ToolLevel::Detail),
            (ToolLevel::Detail, 0, ToolLevel::None),
        ] {
            let e = eff(&s(Narrated, Narrated, max, false), 0, declared);
            assert_eq!(e.tool_activity, want, "max {max:?} declared {declared}");
        }
    }

    #[test]
    fn detail_is_lowered_for_unverified_groups_and_covered_turns() {
        let set = s(Narrated, Narrated, ToolLevel::Detail, false);
        let go =
            |v, direct, covered| effective_output(&set, 0, DE, v, direct, covered).tool_activity;
        assert_eq!(go(V, true, false), ToolLevel::Detail);
        assert_eq!(
            go(Verification::None, true, false),
            ToolLevel::Status,
            "unverified instance"
        );
        assert_eq!(
            go(V, false, false),
            ToolLevel::Status,
            "not recorded as direct"
        );
        assert_eq!(
            go(V, true, true),
            ToolLevel::Status,
            "covered by a reply hook"
        );
        for v in [
            Verification::OidcJwt,
            Verification::MatrixEvent,
            Verification::SignedWebhook,
            V,
        ] {
            assert_eq!(go(v, false, false), ToolLevel::Status, "{v:?} group");
        }
        // detail_in_groups lifts only the group clamp
        let groups = s(Narrated, Narrated, ToolLevel::Detail, true);
        let g =
            |v, direct, covered| effective_output(&groups, 0, DE, v, direct, covered).tool_activity;
        assert_eq!(g(V, false, false), ToolLevel::Detail);
        assert_eq!(g(Verification::None, false, false), ToolLevel::Status);
        assert_eq!(g(V, false, true), ToolLevel::Status);
        // status is never raised or lowered by the clamps
        let st = effective_output(&set, 0, ST, Verification::None, false, true);
        assert_eq!(st.tool_activity, ToolLevel::Status);
    }

    #[test]
    fn echo_is_effective_but_leaves_an_undeclaring_default_adapter_byte_identical() {
        let echo = |set: &OutputSettings, f: Features| echo_features(f, set, V);
        let none = Features {
            streaming: true,
            ..Default::default()
        };
        assert_eq!(echo(&OutputSettings::default(), none), none);
        // default narrated resolved from UNSPECIFIED stays 0; a lowered default is echoed
        let lowered = echo(&s(Final, Final, ToolLevel::None, false), none);
        assert_eq!(lowered.reply_mode, ReplyMode::Final as i32);
        // a declared mode is echoed as effective
        let f = Features {
            reply_mode: SUM,
            tool_activity: DE,
            ..none
        };
        let e = echo(&s(Final, Final, ToolLevel::Status, false), f);
        assert_eq!((e.reply_mode, e.tool_activity), (SUM, ST));
        let n = echo(
            &OutputSettings::default(),
            Features {
                reply_mode: NARR,
                ..none
            },
        );
        assert_eq!(n.reply_mode, NARR);
        // the declared tool level above the cap is lowered; an unknown number echoes as unspecified
        assert_eq!(
            echo(
                &OutputSettings::default(),
                Features {
                    tool_activity: DE,
                    ..none
                }
            ),
            none
        );
        assert_eq!(
            echo(
                &OutputSettings::default(),
                Features {
                    reply_mode: 99,
                    tool_activity: 99,
                    ..none
                }
            ),
            none
        );
        // the unverified clamp shows at Register too
        let u = echo_features(
            Features {
                tool_activity: DE,
                ..none
            },
            &s(Narrated, Narrated, ToolLevel::Detail, false),
            Verification::None,
        );
        assert_eq!(u.tool_activity, ST);
    }

    #[test]
    fn thinking_needs_every_condition() {
        const STREAM: i32 = DeclaredThinking::ThinkingStream as i32;
        let on = OutputSettings {
            thinking_max: ThinkingLevel::Stream,
            ..Default::default()
        };
        let go = |set: &OutputSettings, d, v, direct, covered| {
            effective_thinking(set, d, v, direct, covered)
        };
        assert!(go(&on, STREAM, V, true, false));
        assert!(!go(&on, 0, V, true, false), "undeclared");
        assert!(!go(&on, 99, V, true, false), "unknown number");
        assert!(
            !go(&OutputSettings::default(), STREAM, V, true, false),
            "cap none"
        );
        assert!(
            !go(&on, STREAM, Verification::None, true, false),
            "unverified"
        );
        assert!(
            !go(&on, STREAM, V, false, false),
            "group without thinking_in_groups"
        );
        assert!(!go(&on, STREAM, V, true, true), "covered");
        let groups = OutputSettings {
            thinking_in_groups: true,
            ..on
        };
        assert!(go(&groups, STREAM, V, false, false));
        assert!(!go(&groups, STREAM, V, false, true));
        assert!(!go(&groups, STREAM, Verification::None, false, false));
        // independent of the reply mode
        let narrow = OutputSettings {
            reply_max: ReplyLevel::Summary,
            reply_default: ReplyLevel::Summary,
            ..on
        };
        assert!(go(&narrow, STREAM, V, true, false));
    }

    #[test]
    fn thinking_echo_is_effective_and_default_echo_unchanged() {
        const STREAM: i32 = DeclaredThinking::ThinkingStream as i32;
        let declared = Features {
            thinking: STREAM,
            ..Default::default()
        };
        // cap none: echoed as UNSPECIFIED
        assert_eq!(
            echo_features(declared, &OutputSettings::default(), V).thinking,
            0
        );
        let on = OutputSettings {
            thinking_max: ThinkingLevel::Stream,
            ..Default::default()
        };
        assert_eq!(echo_features(declared, &on, V).thinking, STREAM);
        assert_eq!(echo_features(declared, &on, Verification::None).thinking, 0);
        assert_eq!(echo_features(Features::default(), &on, V).thinking, 0);
        assert_eq!(
            echo_features(Features::default(), &OutputSettings::default(), V),
            Features::default()
        );
        assert_eq!(
            echo_features(
                Features {
                    thinking: 99,
                    ..Default::default()
                },
                &on,
                V
            )
            .thinking,
            0
        );
    }
}

//! Docs gate for turn resume (risks 411-420, the INSTALL texts and variables, the adapter guide, scenario-gaps row, changelog). No
//! cluster: string presence in the shipped docs, whitespace-normalised.
mod support_docs;
use support_docs::{assert_absent, assert_mentions, read_norm};

#[test]
fn project_state_has_risks_411_to_420() {
    let doc = read_norm("docs/PROJECT-STATE.md");
    let plain = doc.replace("**", "");
    for (n, title) in [
        (
            411,
            "A resumed model may repeat a side effect, and a dangling call may or may not have run.",
        ),
        (412, "Lost on resume."),
        (413, "Re-run hooks."),
        (414, "A covered turn is never resumed."),
        (415, "State 2 duplicates."),
        (416, "The 30 s startup cap."),
        (417, "Stale owner."),
        (
            418,
            "A turn that errors during the SIGTERM drain keeps its row `running`",
        ),
        (
            419,
            "A schedule edited during downtime resumes a `pre_input` turn with the new prompt;",
        ),
        (
            420,
            "One coordinator replica remains (risks 111, 169); no misfire policy.",
        ),
    ] {
        assert!(
            plain.contains(&format!("{n}. {title}")),
            "docs/PROJECT-STATE.md lacks risk {n}: {title}"
        );
    }
}

#[test]
fn install_describes_resume_its_limits_and_variables() {
    let doc = read_norm("docs/INSTALL.md");
    assert_mentions(
        "docs/INSTALL.md",
        &doc,
        &[
            // The operator's switch and the reason for it.
            "`KUBECLAW_TURN_MAX_RESUMES`",
            "`KUBECLAW_TURN_RESUME_MAX_AGE_SECS`",
            "`kubeclaw_turn_resumes_total{kind,outcome}`",
            "### Upgrading to turn resume (migration 0093)",
            // A statement a reader could be harmed by if it went missing: a resumed model can repeat a side effect.
            "A resumed model may therefore repeat a side effect",
            "it may or may not have completed. Check before repeating it.",
            "This tool call was waiting for approval when the coordinator restarted; it did not run.",
            "Every restart that stops a running turn consumes one resume.",
            "Turn resume does not make a second coordinator replica safe",
        ],
    );
    assert_absent(
        "docs/INSTALL.md",
        &doc,
        &["A turn that was running is reported, not re-run."],
    );
}

#[test]
fn the_adapter_guide_describes_the_second_start_and_the_narrowed_code() {
    let doc = read_norm("docs/channel-adapter-guide.md");
    assert_mentions(
        "docs/channel-adapter-guide.md",
        &doc,
        &[
            "A resumed turn re-emits its Start.",
            "reset that turn's render",
            "receives the End unsolicited",
            "`KUBECLAW_TURN_MAX_RESUMES + 1`",
            "the turn could not be resumed",
        ],
    );
}

#[test]
fn scenario_gaps_marks_restart_autonomy_present() {
    let doc = read_norm("docs/scenario-gaps.md");
    assert_mentions(
        "docs/scenario-gaps.md",
        &doc,
        &[
            "| Long-running autonomy across restarts | present |",
            "`KUBECLAW_TURN_MAX_RESUMES`",
            "no schedule misfire policy",
        ],
    );
}

#[test]
fn changelog_has_the_turn_resume_entry() {
    assert_mentions(
        "CHANGELOG.md",
        &read_norm("CHANGELOG.md"),
        &[
            "Turn resume across restarts",
            "`0093`",
            "KUBECLAW_TURN_MAX_RESUMES=0",
            "KUBECLAW_TURN_RESUME_MAX_AGE_SECS",
            "Adapters see a second Start.",
        ],
    );
}

#[test]
fn the_durable_turns_spec_points_at_its_successor() {
    assert_mentions(
        "docs/specs/2026-11-30-v2-durable-turns.md",
        &read_norm("docs/specs/2026-11-30-v2-durable-turns.md"),
        &["Superseded in part by `docs/specs/2026-12-01-v2-turn-resume.md`"],
    );
}

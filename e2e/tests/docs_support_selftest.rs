//! Self-tests of the shared doc-test helper `support_docs` (docs/specs/2026-11-29-v2-ci-and-doc-tests.md D3a). The helper's
//! checks are what the doc-test files rely on; a helper that silently passes would hollow all of them, so each check is shown to
//! fail on the input it exists to refuse. No cluster: strings and files only.
use std::time::Instant;

mod support_docs;
use support_docs::*;

const DOC: &str = "# Title\n\n## Operating thinking\n\n| `field` | meaning |\n| --- | --- |\n| `thinking_max` | none or stream |\n\nThe configured model must support thinking.\n";

#[test]
fn matching_needles_pass_and_read_norm_collapses_whitespace() {
    let norm = normalise(DOC);
    assert_mentions(
        "doc",
        &norm,
        &[
            "## Operating thinking",
            "| `thinking_max` | none or stream |",
            "The configured model must support thinking.",
        ],
    );
    assert_absent("doc", &norm, &["not in the document", "stream or none"]);
    assert_heading("doc", DOC, "## Operating thinking");
    assert_table_row("doc", DOC, "| `thinking_max` |");
    assert_eq!(normalise("  a \n\t b   c\n"), "a b c");
    let real = read_norm("CHANGELOG.md");
    assert!(
        !real.contains('\n') && !real.contains("  "),
        "read_norm must be one line with single spaces"
    );
    assert_eq!(
        real,
        read_raw("CHANGELOG.md")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    );
    assert!(repo_root().join("docs").is_dir());
}

#[test]
#[should_panic(expected = "doc does not mention 1 of 2 needle(s)")]
fn a_missing_needle_fails() {
    assert_mentions(
        "doc",
        &normalise(DOC),
        &[
            "The configured model must support thinking.",
            "The configured model must support streaming.",
        ],
    );
}

#[test]
#[should_panic(expected = "doc still contains 1 of 2 forbidden needle(s)")]
fn a_present_forbidden_needle_fails() {
    assert_absent(
        "doc",
        &normalise(DOC),
        &["no such text", "must support thinking"],
    );
}

#[test]
#[should_panic(expected = "doc has no heading \"## Operating streaming\"")]
fn a_missing_heading_fails() {
    assert_heading("doc", DOC, "## Operating streaming");
}

#[test]
#[should_panic(expected = "doc has no heading \"## Operating\"")]
fn a_heading_must_match_the_whole_line() {
    assert_heading("doc", DOC, "## Operating");
}

#[test]
#[should_panic(expected = "doc has no table row starting \"| `thinking_in_groups` |\"")]
fn a_missing_table_row_fails() {
    assert_table_row("doc", DOC, "| `thinking_in_groups` |");
}

#[test]
#[should_panic(expected = "doc has no table row")]
fn a_non_table_line_is_not_a_table_row() {
    assert_table_row("doc", DOC, "The configured");
}

fn panic_text(f: impl FnOnce() + std::panic::UnwindSafe) -> String {
    let e = std::panic::catch_unwind(f).expect_err("the call must panic");
    e.downcast_ref::<String>()
        .cloned()
        .or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string()))
        .expect("a text panic")
}

#[test]
fn every_failing_needle_of_one_call_is_reported_with_its_closest_passage() {
    let norm = normalise(DOC);
    let msg = panic_text(|| {
        assert_mentions(
            "INSTALL.md",
            &norm,
            &[
                "| `thinking_max` | none or stream |",
                "The configured model must support streaming.",
                "| `thinking_min` | none |",
            ],
        )
    });
    let first = msg.lines().next().unwrap();
    assert_eq!(
        first, "INSTALL.md does not mention 2 of 3 needle(s)",
        "the first line is stable and grep-able"
    );
    assert!(
        msg.contains("[1/2] missing needle: \"The configured model must support streaming.\""),
        "{msg}"
    );
    assert!(
        msg.contains("[2/2] missing needle: \"| `thinking_min` | none |\""),
        "{msg}"
    );
    assert!(
        msg.contains("The configured model must support thinking."),
        "the closest passage is printed: {msg}"
    );
    assert!(
        msg.contains("the first 34 character(s) of the needle are in the document"),
        "the point of divergence is printed: {msg}"
    );
    assert!(
        msg.contains("| `thinking_max` | none or stream |"),
        "the closest passage of the second needle is the neighbouring row: {msg}"
    );
}

#[test]
fn a_forbidden_needle_is_reported_where_it_occurs() {
    let norm = normalise(DOC);
    let msg = panic_text(|| assert_absent("ADMIN-API.md", &norm, &["must support thinking"]));
    assert_eq!(
        msg.lines().next().unwrap(),
        "ADMIN-API.md still contains 1 of 1 forbidden needle(s)"
    );
    assert!(
        msg.contains("occurrence 1 at byte")
            && msg.contains("The configured model must support thinking."),
        "{msg}"
    );
}

#[test]
fn the_closest_passage_is_the_right_window_of_a_small_document() {
    let doc = "alpha one two three. The budget must be below the maximum output tokens of the profile. omega four five six.";
    let p = closest_passage(
        doc,
        "The budget must stay below the maximum output tokens of the profile.",
    )
    .expect("a passage");
    assert!(
        p.text
            .contains("The budget must be below the maximum output tokens of the profile."),
        "{}",
        p.text
    );
    let far = closest_passage(doc, "completely unrelated wording xyzzy plugh").map(|p| p.text);
    assert!(
        far.is_none(),
        "a needle sharing nothing with the document has no passage: {far:?}"
    );
    assert!(closest_passage("", "x y z").is_none() && closest_passage(doc, "   ").is_none());
    // A one-character typo inside a long identifier still finds the identifier.
    let q = closest_passage(
        "see `KUBECLAW_THINKING_BUDGET_TOKENS` for the budget",
        "`KUBECLAW_THINKING_BUDGET_TOKEN`x",
    )
    .expect("a passage");
    assert!(
        q.text.contains("KUBECLAW_THINKING_BUDGET_TOKENS"),
        "{}",
        q.text
    );
}

#[test]
fn the_closest_passage_stays_bounded_on_a_large_document() {
    // About 1 MB of repetitive prose in which every word of the needle is common.
    let sentence = "The configured model must support thinking and the budget is below the maximum output tokens. ";
    let doc = sentence.repeat(11_000);
    assert!(doc.len() > 1_000_000);
    let needle = "The configured model must support streaming and the budget is above the minimum input tokens of every profile that is configured";
    let t = Instant::now();
    let p = closest_passage(&doc, needle).expect("a passage");
    let took = t.elapsed();
    assert!(
        p.text.chars().count() <= PASSAGE_CAP,
        "the passage is {} characters",
        p.text.chars().count()
    );
    assert!(p.text.contains("The configured model must support"));
    assert!(
        took.as_secs() < 20,
        "closest_passage took {took:?} on a 1 MB document"
    );
    // The message of a whole failing call is bounded too: many failing needles each print one capped passage.
    let many: Vec<String> = (0..20).map(|i| format!("{needle} {i}")).collect();
    let refs: Vec<&str> = many.iter().map(String::as_str).collect();
    let t = Instant::now();
    let msg = panic_text(|| assert_mentions("big", &doc, &refs));
    assert!(
        msg.len() < 20 * (PASSAGE_CAP * 3 + needle.len() * 2 + 400),
        "message of {} bytes",
        msg.len()
    );
    assert!(
        t.elapsed().as_secs() < 120,
        "20 failing needles took {:?}",
        t.elapsed()
    );
}

/// The cluster entry points and the spawners of the cluster client that gate_selection.rs forbids in a no-cluster file, spelled
/// in pieces so this file does not contain them either (gate_selection scans this file too). The last test checks that this list
/// still equals gate_selection.rs's.
fn forbidden() -> Vec<String> {
    let k = concat!("kube", "ctl");
    let mut v: Vec<String> = [
        concat!("ensure_", "control_plane"),
        concat!("shared_", "ring"),
        concat!("Port", "Forward"),
        concat!("admin_", "session"),
        concat!("bring_up_broker_", "and_coordinator"),
        concat!("seed_e2e_", "fixture"),
        concat!("adopt_or_", "bring_up"),
        concat!("probe_", "exec"),
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    v.extend([
        format!("{k}("),
        format!("{k}_apply"),
        format!("{k}_cmd"),
        format!("{k}_run_rm"),
        format!("\"{k}\""),
    ]);
    v.extend([
        k.to_string(),
        concat!("port", "-forward").to_string(),
        concat!("std::pro", "cess").to_string(),
        concat!("Command", "::new").to_string(),
        concat!("Tcp", "Stream").to_string(),
    ]);
    v
}

#[test]
fn the_helper_source_has_no_cluster_entry_point_and_does_not_spawn_anything() {
    let src = std::fs::read_to_string(repo_root().join("e2e/tests/support_docs/mod.rs"))
        .expect("the helper source");
    assert!(
        src.contains("pub fn assert_mentions"),
        "reading the right file"
    );
    for f in forbidden() {
        assert!(!src.contains(&f), "support_docs/mod.rs must not contain {f:?}: it is shared by the cluster-free doc tests");
    }
}

#[test]
fn the_forbidden_list_covers_gate_selection_rs() {
    let gate = std::fs::read_to_string(repo_root().join("e2e/tests/gate_selection.rs"))
        .expect("gate_selection.rs");
    let at = gate
        .find("const CLUSTER_ENTRY_POINTS")
        .expect("the entry point list");
    let list = &gate[at..at + gate[at..].find("];").unwrap()];
    let theirs: Vec<&str> = list.split('"').skip(1).step_by(2).collect();
    assert!(theirs.len() >= 8, "parsed the list: {theirs:?}");
    let ours = forbidden();
    for t in theirs {
        assert!(
            ours.iter().any(|o| o == t),
            "gate_selection.rs forbids {t:?} but the helper self-test does not check it"
        );
    }
    assert!(
        gate.contains("const KUBECTL_ALLOWED"),
        "gate_selection.rs still names the kubectl allow-list"
    );
}

#[test]
fn a_long_forbidden_needle_is_shortened_so_its_context_after_it_is_still_shown() {
    let long = "forbidden ".repeat(50); // 500 characters, longer than PASSAGE_CAP
    let doc = format!("the words before the needle {long}and the words after the needle end here");
    let msg = panic_text(|| assert_absent("doc", &doc, &[long.as_str()]));
    let head: String = long.chars().take(120).collect();
    assert!(
        msg.contains(&format!(
            "the words before the needle {head}…and the words after the needle end here"
        )),
        "the occurrence shows the needle's first 120 characters, `…` and the text after it: {msg}"
    );
    assert!(
        msg.len() < 1500,
        "the message stays short: {} bytes",
        msg.len()
    );
}

#[test]
#[should_panic(expected = "doc still contains 1 of 2 forbidden needle(s)")]
fn an_empty_forbidden_needle_fails_and_is_not_skipped() {
    assert_absent("doc", DOC, &["not in the document", ""]);
}

#[test]
fn an_empty_forbidden_needle_fails_on_an_empty_document_and_says_why() {
    let msg = panic_text(|| assert_absent("empty", "", &[""]));
    assert!(
        msg.starts_with("empty still contains 1 of 1 forbidden needle(s)")
            && msg.contains("the empty needle is contained in every document"),
        "{msg}"
    );
}

const RISKS: &str = "## 3. What is built\n\n999. **Before the list.** A numbered line outside the accepted-risks list.\n\n## 4. Accepted risks (carried, not forgotten)\n\n9. Not a risk of the list but a step.\n\n445. **Rationale.** Text.\n446. Plain title.\n   447. **Indented.** Text.\nSee 448. Elsewhere.\n- 449. **In a bullet.** Text.\n450. **Last in the list.** Text.\n\n## 5. What to do next\n\n451. **After the list.** A numbered line past the list.\n";
const GAPS: &str = "| # | Scenario | Status | Notes |\n| 1 | Web chat | partial | x |\n| Data governance | present | Retention. |\n|  Extension ecosystem (release tags, SDK)  |  partial  | y |\nData governance | not a row\n";

#[test]
fn risk_exists_reads_only_column_zero_bold_numbered_lines_of_the_accepted_risks_list() {
    assert!(risk_exists(RISKS, 445) && risk_exists(RISKS, 450));
    assert!(
        !risk_exists(RISKS, 446),
        "a plain (not bold) title is not a risk line"
    );
    assert!(
        !risk_exists(RISKS, 447),
        "an indented line is not at column 0"
    );
    assert!(
        !risk_exists(RISKS, 448),
        "a number inside a sentence is no risk"
    );
    assert!(
        !risk_exists(RISKS, 449),
        "a bullet is not a numbered risk line"
    );
    assert!(!risk_exists(RISKS, 9), "a non-bold step is not a risk");
    assert!(
        !risk_exists(RISKS, 999),
        "a numbered line before the accepted-risks heading does NOT count"
    );
    assert!(
        !risk_exists(RISKS, 451),
        "a numbered line after the next `## ` heading does NOT count"
    );
    assert!(!risk_exists(RISKS, 444) && !risk_exists("", 1));
    assert_eq!(highest_risk(RISKS), 450, "999 and 451 are outside the list");
    assert_eq!(highest_risk("no risks here\n"), 0);
    assert_eq!(
        highest_risk("445. **No heading.** Text.\n"),
        0,
        "without the accepted-risks heading nothing counts"
    );
}

#[test]
fn the_real_risk_list_is_found_and_its_highest_number_derived() {
    let raw = read_raw("docs/PROJECT-STATE.md");
    assert!(risk_exists(&raw, 405) && risk_exists(&raw, 444));
    assert!(highest_risk(&raw) >= 444);
    assert_risk_exists(444);
}

#[test]
#[should_panic(expected = "docs/PROJECT-STATE.md has no accepted-risk entry 99999")]
fn a_missing_risk_fails() {
    assert_risk_exists(99999);
}

#[test]
fn scenario_status_is_the_second_cell_of_the_row_named_by_its_first() {
    assert_eq!(
        scenario_status(GAPS, "Data governance").as_deref(),
        Some("present")
    );
    assert_eq!(
        scenario_status(GAPS, "Extension ecosystem (release tags, SDK)").as_deref(),
        Some("partial")
    );
    assert_eq!(
        scenario_status(GAPS, "Web chat"),
        None,
        "the name is the first cell only"
    );
    assert_eq!(scenario_status(GAPS, "Absent row"), None);
    assert_scenario_status("Data governance", "present");
}

#[test]
#[should_panic(expected = "has status \"present\", expected \"partial\"")]
fn a_wrong_status_fails() {
    assert_scenario_status("Data governance", "partial");
}

#[test]
#[should_panic(expected = "has no table row \"No such scenario\"")]
fn a_missing_scenario_row_fails() {
    assert_scenario_status("No such scenario", "present");
}

#[test]
fn changelog_mentions_is_a_whitespace_normalised_keyword_search() {
    let log = "## [0.1.0]\n\n- Usage accounting\n  and budgets (`0092`).\n";
    assert!(changelog_mentions(log, "Usage accounting and budgets"));
    assert!(changelog_mentions(log, "`0092`"));
    assert!(!changelog_mentions(log, "`0093`"));
    assert_changelog_mentions(&["Operator changes"]);
}

#[test]
#[should_panic(expected = "CHANGELOG.md does not mention 1 of 2 keyword(s)")]
fn a_missing_changelog_keyword_fails() {
    assert_changelog_mentions(&["Operator changes", "no such changelog keyword xyzzy"]);
}

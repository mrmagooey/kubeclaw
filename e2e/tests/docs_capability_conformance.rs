//! Docs gate for the capability conformance suite (#109). No cluster: string presence in the shipped docs,
//! whitespace-normalised, plus the check ids compared with the suite's own `CHECKS` table.
use std::path::PathBuf;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent().expect("e2e crate has a parent").to_path_buf()
}
fn read_raw(rel: &str) -> String {
    std::fs::read_to_string(repo_root().join(rel)).unwrap_or_else(|e| panic!("reading {rel}: {e}"))
}
fn read_norm(rel: &str) -> String {
    read_raw(rel).split_whitespace().collect::<Vec<_>>().join(" ")
}
fn assert_mentions(name: &str, doc: &str, needles: &[&str]) {
    let missing: Vec<&&str> = needles.iter().filter(|n| !doc.contains(**n)).collect();
    assert!(missing.is_empty(), "{name} does not mention: {missing:?}");
}
/// The text from `start` up to the next `\n## ` (or the end).
fn section<'a>(doc: &'a str, start: &str) -> &'a str {
    let at = doc.find(start).unwrap_or_else(|| panic!("no section starting {start:?}"));
    let rest = &doc[at + start.len()..];
    &doc[at..at + start.len() + rest.find("\n## ").unwrap_or(rest.len())]
}
/// Every `("C<digits>"` first literal of `pub const CHECKS` in the suite's lib.rs.
fn check_ids(src: &str) -> Vec<String> {
    let at = src.find("pub const CHECKS").expect("lib.rs has pub const CHECKS");
    let rest = &src[at..];
    let body = &rest[..rest.find("];").expect("CHECKS ends with ];")];
    body.split("(\"C")
        .skip(1)
        .map(|p| {
            let digits: String = p.chars().take_while(char::is_ascii_digit).collect();
            assert!(!digits.is_empty(), "malformed CHECKS entry");
            format!("C{digits}")
        })
        .collect()
}

const GUIDE: &str = "docs/capability-author-guide.md";
const LIB: &str = "conformance/capability/src/lib.rs";
const S5L: &str = "## 5l. Conformance suite";

#[test]
fn the_guide_section_lists_every_check_id() {
    let ids = check_ids(&read_raw(LIB));
    assert_eq!(ids.len(), 18, "the suite has 18 checks: {ids:?}");
    let guide = read_raw(GUIDE);
    let sec = section(&guide, S5L);
    let missing: Vec<&String> = ids.iter().filter(|id| !sec.contains(&format!("| {id} |"))).collect();
    assert!(missing.is_empty(), "section 5l has no table row for: {missing:?}");
}

#[test]
fn the_guide_section_documents_the_cli() {
    let guide = read_norm(GUIDE);
    let sec = section(&guide, S5L);
    assert_mentions("section 5l", sec, &[
        "--url",
        "--audience",
        "--keys-bind",
        "--signing-key-file",
        "--tool",
        "--arguments",
        "--wait-secs",
        "KUBECLAW_BROKER_URL",
        "test environments only",
        "PASS",
        "FAIL",
        "SKIP",
        "kubeclaw-conformance-capability",
    ]);
}

#[test]
fn section_5l_documents_the_typ_and_purpose_fence_checks_and_jwks() {
    let guide = read_norm(GUIDE);
    let sec = section(&guide, S5L);
    assert_mentions("section 5l", sec, &[
        "| C10 | wrong token type (5b) | a validly signed broker-typ token and tunnel-typ token, both with the correct `aud`",
        "| C15 | probe token refused on tools/call (5m)",
        "| C16 | lifecycle token refused on tools/call (5m)",
        "| C18 | task_event token refused on tools/call (5o)",
        "| C17 | hook call (5n / server guide hooks) | with `--hook`",
        "--hook",
        "only your capability can enforce it",
        "Some(\"lifecycle\") => is_lifecycle_hook(tool)",
        "GET /keys.jwks",
    ]);
}

#[test]
fn section_5l_sits_between_5k_and_6() {
    let guide = read_raw(GUIDE);
    let k = guide.find("\n## 5k. ").expect("5k");
    let l = guide.find(&format!("\n{S5L}")).expect("5l");
    let six = guide.find("\n## 6. What to expect").expect("6");
    assert!(k < l && l < six, "5l must follow 5k and precede section 6");
}

#[test]
fn section_5i_points_to_5l() {
    let guide = read_raw(GUIDE);
    assert!(section(&guide, "## 5i.").contains("5l"), "section 5i does not point to 5l");
}

#[test]
fn the_changelog_cites_109() {
    let log = read_raw("CHANGELOG.md");
    let start = log.find("## [0.1.0]").expect("a 0.1.0 section");
    let rest = &log[start + 5..];
    let sec = &rest[..rest.find("\n## [").unwrap_or(rest.len())];
    assert!(
        sec.lines().any(|l| l.starts_with("- ") && l.contains("#109") && l.contains("kubeclaw-conformance-capability")),
        "no [0.1.0] bullet cites #109 and kubeclaw-conformance-capability"
    );
}

#[test]
fn the_probe_can_see_a_missing_string() {
    assert!(std::panic::catch_unwind(|| assert_mentions("d", "abc", &["zzz"])).is_err());
}

#[test]
fn check_ids_parses_and_does_not_confuse_c1_with_c12() {
    let src = "pub const CHECKS: &[(&str, &str)] = &[\n (\"C1\", \"a\"),\n (\"C12\", \"b\"),\n];\n(\"C99\", \"x\")";
    assert_eq!(check_ids(src), vec!["C1", "C12"]);
    let sec = "| C12 | b |";
    assert!(!sec.contains("| C1 |"));
}

#[test]
fn section_panics_on_a_missing_heading() {
    assert!(std::panic::catch_unwind(|| section("abc", "## nope")).is_err());
}

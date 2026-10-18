//! Docs gate for per-user capability credentials (#118). No cluster: string presence in the shipped docs, whitespace-normalised.
use std::path::PathBuf;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("e2e crate has a parent")
        .to_path_buf()
}
fn read_raw(rel: &str) -> String {
    std::fs::read_to_string(repo_root().join(rel)).unwrap_or_else(|e| panic!("reading {rel}: {e}"))
}
fn read_norm(rel: &str) -> String {
    read_raw(rel)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}
fn assert_mentions(name: &str, doc: &str, needles: &[&str]) {
    let missing: Vec<&&str> = needles.iter().filter(|n| !doc.contains(**n)).collect();
    assert!(missing.is_empty(), "{name} does not mention: {missing:?}");
}
/// From `start` to the next `### ` or `## ` heading (newline- or, in normalised text, space-separated) or the end.
fn subsection<'a>(doc: &'a str, start: &str) -> &'a str {
    let at = doc
        .find(start)
        .unwrap_or_else(|| panic!("no heading {start:?}"));
    let rest = &doc[at + start.len()..];
    let end = ["\n### ", " ### ", "\n## ", " ## "]
        .iter()
        .filter_map(|d| rest.find(d))
        .min()
        .unwrap_or(rest.len());
    &doc[at..at + start.len() + end]
}

const GUIDE: &str = "docs/capability-author-guide.md";
const H: &str = "### Per-user credentials";

#[test]
fn the_subsection_sits_after_third_party_credentials_and_before_verify() {
    let g = read_raw(GUIDE);
    let a = g
        .find("\n### Third-party credentials")
        .expect("third-party");
    let b = g.find(&format!("\n{H}")).expect("per-user credentials");
    let c = g
        .find("\n### Verify the coordinator's calls")
        .expect("verify");
    assert!(a < b && b < c, "order: third-party < per-user < verify");
}

#[test]
fn the_subsection_names_the_field_header_meta_lifetime_and_refusals() {
    let g = read_norm(GUIDE);
    assert_mentions(
        "per-user credentials",
        subsection(&g, H),
        &[
            "user_credentials",
            "x-kubeclaw-user-credentials",
            "kubeclaw/user_services",
            "120 seconds",
            "x-kubeclaw-token",
            "credential:<name>",
            "/secret <name>",
            "direct message",
            "is not permitted to use credential(s)",
            "needs a direct conversation",
            "is awaiting admin approval",
            "is not available",
            "user credentials unavailable for this turn",
            "never cache",
            "never log",
            "sixteen",
            "No pod binding",
            "never follow redirects",
            "under your configured broker origin",
            "never put it in a tool result",
            "can return a broker-style",
            "not the capability",
        ],
    );
}

#[test]
fn the_5i_header_table_lists_the_new_header_and_the_stale_unsupported_claims_are_gone() {
    let g = read_norm(GUIDE);
    let s5i = subsection(&g, "## 5i.");
    assert_mentions(
        "5i",
        s5i,
        &[
            "x-kubeclaw-user-credentials",
            "kubeclaw/user_services",
            "Per-user credentials",
        ],
    );
    assert!(
        !g.contains("Per-user upstream credentials are not supported (forgejo #118)"),
        "5k still says unsupported"
    );
    assert!(
        !g.contains("Per-user credentials for capabilities are a recorded non-goal"),
        "5j still says a non-goal"
    );
}

#[test]
fn the_manifest_field_is_documented_where_the_fields_are_listed() {
    assert_mentions(
        "capability-server-guide",
        &read_norm("docs/capability-server-guide.md"),
        &["user_credentials"],
    );
    assert_mentions(
        "ADMIN-API",
        &read_norm("docs/ADMIN-API.md"),
        &["user_credentials"],
    );
}

#[test]
fn the_changelog_cites_118() {
    let log = read_raw("CHANGELOG.md");
    let start = log.find("## [0.1.0]").expect("a 0.1.0 section");
    let rest = &log[start + 5..];
    let sec = &rest[..rest.find("\n## [").unwrap_or(rest.len())];
    assert!(
        sec.lines().any(|l| l.starts_with("- ")
            && l.contains("#118")
            && l.contains("user_credentials")
            && l.contains("x-kubeclaw-user-credentials")),
        "no [0.1.0] bullet cites #118 with user_credentials and the header"
    );
}

#[test]
fn the_probe_can_see_a_missing_string_and_a_missing_heading() {
    assert!(std::panic::catch_unwind(|| assert_mentions("d", "abc", &["zzz"])).is_err());
    assert!(std::panic::catch_unwind(|| subsection("abc", "### nope")).is_err());
}

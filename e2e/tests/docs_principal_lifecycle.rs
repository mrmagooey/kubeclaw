//! Docs gate for the principal lifecycle hooks (#99). No cluster: string presence in the shipped docs, whitespace-normalised.
use std::path::PathBuf;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("e2e crate has a parent")
        .to_path_buf()
}
fn read_norm(rel: &str) -> String {
    std::fs::read_to_string(repo_root().join(rel))
        .unwrap_or_else(|e| panic!("reading {rel}: {e}"))
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}
fn assert_mentions(name: &str, doc: &str, needles: &[&str]) {
    let missing: Vec<&&str> = needles.iter().filter(|n| !doc.contains(**n)).collect();
    assert!(missing.is_empty(), "{name} does not mention: {missing:?}");
}
/// The text from `start` up to the next `## ` heading (or the end).
fn section<'a>(doc: &'a str, start: &str) -> &'a str {
    let at = doc
        .find(start)
        .unwrap_or_else(|| panic!("no section starting {start:?}"));
    let rest = &doc[at + start.len()..];
    &doc[at..at + start.len() + rest.find(" ## ").unwrap_or(rest.len())]
}

const GUIDE: &str = "docs/capability-author-guide.md";
const HOOKS: [&str; 3] = [
    "kubeclaw/on_principal_disabled",
    "kubeclaw/on_principal_enabled",
    "kubeclaw/on_principal_erased",
];

#[test]
fn section_5m_documents_the_contract() {
    let guide = read_norm(GUIDE);
    let s = section(&guide, "## 5m. Principal lifecycle hooks");
    assert_mentions("guide 5m", s, &HOOKS);
    assert_mentions(
        "guide 5m",
        s,
        &[
            "event_id",
            "occurred_at", // the argument keys
            "`purpose` = `lifecycle`",
            "`kubeclaw-lifecycle`", // the token
            "refuse these three hooks for any token whose `purpose` is not `lifecycle`",
            "deduplicate by `event_id`",
            "order is preserved",
            "at-least-once",
            "7 days",
            "backoff",
            "isError",
            "registered after",
            "delete everything held for the principal",
            "re-running erase on an older tombstone marks it erased and announces `erased` once",
        ],
    );
}

#[test]
fn section_5m_sits_after_5l_and_before_6() {
    let guide = read_norm(GUIDE);
    let l = guide.find("## 5l. Conformance suite").expect("5l");
    let m = guide.find("## 5m. Principal lifecycle hooks").expect("5m");
    let six = guide.find("## 6. What to expect").expect("6");
    assert!(l < m && m < six, "5m must sit between 5l and 6");
}

#[test]
fn the_other_guide_spots_name_the_new_hooks_and_token() {
    let guide = read_norm(GUIDE);
    assert_mentions(
        "guide identity table",
        &guide,
        &["`kubeclaw-lifecycle`", "`\"lifecycle\"`"],
    );
    let i5 = section(&guide, "## 5i. What the coordinator sends you");
    assert_mentions("guide 5i", i5, &["lifecycle", "5m"]);
    let server = read_norm("docs/capability-server-guide.md");
    assert_mentions("server guide hooks table", &server, &HOOKS);
    assert_mentions(
        "admin api",
        &read_norm("docs/ADMIN-API.md"),
        &["user_erased"],
    );
}

#[test]
fn the_changelog_0_1_0_bullet_cites_99() {
    let log = read_norm("CHANGELOG.md");
    let release = section(&log, "## [0.1.0]");
    assert!(
        release.contains("#99")
            && release.contains("kubeclaw/on_principal_disabled")
            && release.contains("0047_principal_lifecycle.sql"),
        "CHANGELOG [0.1.0] needs the #99 bullet with the hook names and the migration"
    );
}

#[test]
fn admin_api_enable_section_documents_the_409() {
    let api = read_norm("docs/ADMIN-API.md");
    let s = section(&api, "### POST /admin/users/:username/enable");
    let s = &s[..s.find(" ### ").unwrap_or(s.len())];
    assert_mentions("admin api enable section", s, &["409", "user_erased"]);
}

//! Docs gate for guide section 5k, "Fronting an unmodified MCP server" (#115, #118). No cluster: string presence in the
//! shipped docs, whitespace-normalised, plus the forwarded-header list compared with `INBOUND_ALLOW` in the sidecar source.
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
/// GitHub-style heading slug.
fn slug(heading: &str) -> String {
    heading
        .trim()
        .to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_' || *c == ' ')
        .map(|c| if c == ' ' { '-' } else { c })
        .collect()
}
fn anchors_of(rel: &str) -> Vec<String> {
    let mut in_fence = false;
    let mut out = Vec::new();
    for line in read_raw(rel).lines() {
        if line.starts_with("```") {
            in_fence = !in_fence;
        } else if !in_fence && line.starts_with('#') {
            out.push(slug(line.trim_start_matches('#')));
        }
    }
    out
}
/// The quoted string literals of `const NAME ... ;` in a Rust source file.
fn const_strings(rel: &str, name: &str) -> Vec<String> {
    let src = read_raw(rel);
    let at = src.find(&format!("const {name}")).unwrap_or_else(|| panic!("{rel} has no const {name}"));
    let rest = &src[at..];
    let decl = &rest[rest.find('=').expect("value")..rest.find(';').expect("end")];
    decl.split('"').skip(1).step_by(2).map(str::to_string).collect()
}

const GUIDE: &str = "docs/capability-author-guide.md";
const HEADERS: &str = "reference/capability-auth-proxy/src/headers.rs";
const HEADING: &str = "## 5k. Fronting an unmodified MCP server";
const ANCHOR: &str = "5k-fronting-an-unmodified-mcp-server";

/// The text of section 5k, whitespace-normalised.
fn section() -> String {
    let guide = read_norm(GUIDE);
    let start = guide.find(HEADING).expect("docs/capability-author-guide.md has no section 5k");
    let rest = &guide[start..];
    rest[..rest.find("## 6.").expect("section 6 follows 5k")].to_string()
}

#[test]
fn the_probe_can_see_a_missing_string_and_parse_the_const() {
    assert!(std::panic::catch_unwind(|| assert_mentions("doc", "abc", &["zzz"])).is_err());
    assert_eq!(slug("5k. Fronting an unmodified MCP server"), ANCHOR);
    let allow = const_strings(HEADERS, "INBOUND_ALLOW");
    assert!(allow.contains(&"accept".to_string()) && allow.len() >= 4, "parsed {allow:?}");
}

#[test]
fn section_5k_covers_the_sidecar_pattern_and_its_limits() {
    assert_mentions("section 5k", &section(), &[
        "x-kubeclaw-delegation", "Last-Event-ID", "/healthz", "#118", "reference/capability-auth-proxy",
        "fake-upstream-mcp", "test fixture", "capability-namespace-networkpolicy.yaml", "e2e/tests/capability_auth_proxy.rs",
        "401", "503", "502", "413", "PROXY_TIMEOUT_SECS", "One shared upstream account",
    ]);
}

#[test]
fn the_guides_forwarded_header_list_equals_the_sidecars_allowlist() {
    let sec = section();
    let marker = "forwards only ";
    let at = sec.find(marker).expect("section 5k must contain the sentence 'forwards only <headers>.'") + marker.len();
    let sentence = &sec[at..];
    let sentence = &sentence[..sentence.find(". ").unwrap_or(sentence.len())];
    let mut doc: Vec<String> = sentence
        .split(|c: char| c == ',' || c.is_whitespace())
        .map(|w| w.trim_matches(|c: char| c == '`' || c == '.').to_lowercase())
        .filter(|w| !w.is_empty() && w != "and")
        .collect();
    let mut code = const_strings(HEADERS, "INBOUND_ALLOW");
    doc.sort();
    code.sort();
    assert_eq!(doc, code, "guide 5k forwarded-header list differs from INBOUND_ALLOW in {HEADERS}");
}

#[test]
fn changelog_cites_the_issue_and_the_anchor_resolves() {
    assert_mentions("CHANGELOG [0.1.0]", &{
        let c = read_norm("CHANGELOG.md");
        let s = c.find("## [0.1.0]").expect("0.1.0 section");
        c[s..].to_string()
    }, &["#115"]);
    assert!(anchors_of(GUIDE).contains(&ANCHOR.to_string()), "no heading with anchor {ANCHOR}");
    let raw = read_raw(GUIDE);
    assert!(raw.contains(&format!("](#{ANCHOR})")), "the guide never links to #{ANCHOR} (add it to section 5j or the intro)");
}

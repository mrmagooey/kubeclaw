//! Docs gate for the request `_meta` on capability `tools/call` and the truncation marker (#95, #116). No cluster:
//! string presence in the shipped docs, whitespace-normalised, plus the key spellings compared with the coordinator source.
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
/// The literal of `pub const NAME: &str = "...";` in a Rust source file.
fn const_str(rel: &str, name: &str) -> String {
    let src = read_raw(rel);
    let at = src.find(&format!("pub const {name}: &str")).unwrap_or_else(|| panic!("{rel} has no pub const {name}"));
    let rest = &src[at..];
    let decl = &rest[..rest.find(';').expect("end")];
    decl.split('"').nth(1).unwrap_or_else(|| panic!("{name} has no literal")).to_string()
}

const GUIDE: &str = "docs/capability-author-guide.md";
const CAP_MOD: &str = "crates/coordinator/src/capability/mod.rs";

#[test]
fn the_guide_names_every_meta_key_as_the_coordinator_spells_it() {
    let guide = read_norm(GUIDE);
    for (name, expected) in [
        ("META_TURN_ID", "kubeclaw/turn_id"),
        ("META_TOOL_USE_ID", "kubeclaw/tool_use_id"),
        ("META_MAX_RESPONSE_BYTES", "kubeclaw/max_response_bytes"),
        ("META_TRUNCATED", "kubeclaw/truncated"),
    ] {
        let actual = const_str(CAP_MOD, name);
        assert_eq!(actual, expected, "{name} was renamed in the coordinator: update the guide and this gate");
        assert!(guide.contains(&actual), "the guide does not mention {actual}");
    }
}

#[test]
fn the_guide_documents_the_request_meta_and_truncation_contract() {
    let guide = read_norm(GUIDE);
    assert_mentions("capability guide", &guide, &[
        "params._meta",
        "[output truncated by the capability: <N> bytes omitted]",
        "request less or paginate",
        "omitted_bytes",
        "`MAX_RESPONSE_BYTES`, `capability/mod.rs`",
    ]);
    assert!(!guide.contains("`MAX_RESPONSE_BYTES`, `mcp.rs`"), "the constant moved to capability/mod.rs");
}

#[test]
fn the_changelog_cites_both_issues() {
    let log = read_raw("CHANGELOG.md");
    let start = log.find("## [0.1.0]").expect("a 0.1.0 section");
    let rest = &log[start + 5..];
    let section = &rest[..rest.find("\n## [").unwrap_or(rest.len())];
    assert!(
        section.lines().any(|l| l.starts_with("- ") && l.contains("#95") && l.contains("#116")),
        "no [0.1.0] bullet cites both #95 and #116"
    );
}

#[test]
fn the_probe_can_see_a_missing_string() {
    assert!(std::panic::catch_unwind(|| assert_mentions("d", "abc", &["zzz"])).is_err());
}

#[test]
fn const_str_panics_on_a_missing_const() {
    assert!(std::panic::catch_unwind(|| const_str(CAP_MOD, "META_NO_SUCH_KEY")).is_err());
}

#[test]
fn the_guides_example_request_carries_exactly_the_three_request_keys() {
    let guide = read_raw(GUIDE);
    let at = guide.find("\"method\": \"tools/call\"").expect("the guide has the example request");
    let start = guide[..at].rfind("```json\n").expect("example is a json fence") + "```json\n".len();
    let end = start + guide[start..].find("```").expect("fence end");
    let v: serde_json::Value = serde_json::from_str(&guide[start..end]).expect("the example is valid JSON");
    let meta = v["params"]["_meta"].as_object().expect("params._meta is an object");
    let mut got: Vec<&str> = meta.keys().map(String::as_str).collect();
    got.sort_unstable();
    let mut want: Vec<String> = ["META_TURN_ID", "META_TOOL_USE_ID", "META_MAX_RESPONSE_BYTES"].iter().map(|n| const_str(CAP_MOD, n)).collect();
    want.sort_unstable();
    assert_eq!(got, want);
}

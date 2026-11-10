//! Docs gate for capability `tools` (docs/specs/2026-11-09-v2-capability-tools.md section 9). No cluster: string presence in the shipped
//! docs, whitespace-normalised, plus the refusal/warning templates compared with the validation source and the digest test vector
//! compared with the unit test that pins it.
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

const GUIDE: &str = "docs/capability-author-guide.md";
const ADMIN: &str = "docs/ADMIN-API.md";
const HEADING: &str = "## 5k-2. Controlling a server's tool surface (`tools`)";
const VECTOR_DIGEST: &str = "a5aef6b946c4ada7c105d6e333d355c06583cc04a6810a6d64563949d4406a93";
const VECTOR_CANONICAL: &str = r#"{"description":"Echo the text back.","inputSchema":{"properties":{"text":{"type":"string"}},"required":["text"],"type":"object"},"name":"echo"}"#;

fn section() -> String {
    // Cut on the raw text (a real level-2 heading starts a line), then normalise whitespace.
    let guide = read_raw(GUIDE);
    let start = guide.find(HEADING).expect("the guide has no section 5k-2");
    let rest = &guide[start..];
    let tail = &rest[HEADING.len()..];
    rest[..HEADING.len() + tail.find("\n## ").expect("a level-2 heading follows 5k-2")].split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The refusal and warning templates as users read them (`<name>` placeholders), and as the source formats them.
const DOC_TEXTS: [&str; 10] = [
    "tools.pins names <name>, which tools.allow does not list",
    "tools.descriptions names <name>, which tools.allow does not list",
    "tools.allow names <name>, which the last listing does not contain",
    "tools.pins.<name> names a tool the last listing does not contain",
    "tools.descriptions.<name> names a tool the last listing does not contain",
    "tools.pins.<name> does not match the last listing (<sha256>)",
    "approval_tools item <name> names a tool that tools.allow excludes",
    "parallel_tools item <name> names a tool that tools.allow excludes",
    "tool_not_allowed",
    "tool_pin_unverified",
];
const SOURCE_TEXTS: [&str; 7] = [
    "tools.pins names {name}, which tools.allow does not list",
    "tools.descriptions names {name}, which tools.allow does not list",
    "tools.allow names {name}, which the last listing does not contain",
    "tools.pins.{name} names a tool the last listing does not contain",
    "tools.descriptions.{name} names a tool the last listing does not contain",
    "tools.pins.{name} does not match the last listing ({})",
    "{field} item {i} names a tool that tools.allow excludes",
];

#[test]
fn the_guide_section_documents_the_members_the_digest_the_vector_and_the_workflow() {
    let s = section();
    assert_mentions(
        "guide 5k-2",
        &s,
        &[
            "`allow`", "`pins`", "`descriptions`", "kubeclaw.tool.v1", "sha256", "object keys sorted", "array order", "compact",
            VECTOR_DIGEST, VECTOR_CANONICAL,
            "kubeclaw-admin registry tools", "register", "set `allow`",
            "reserved hook name", "invalid model name", "duplicate", "description override",
            "enforced at listing time", "extra listing", "probe identity", "per-user",
            "`tools: {}`", "allow nothing", "replaces the whole manifest",
            "`reserved_name`", "`invalid_name`", "`duplicate`", "`not_allowed`", "`pin_mismatch`",
            "capability.tool_drift", "does not cap", "Register `tools` only after every coordinator replica",
            "`tool_not_allowed`", "`tool_pin_unverified`",
        ],
    );
}

#[test]
fn the_admin_api_documents_the_field_the_refusals_the_warnings_the_endpoint_and_the_gateway_codes() {
    let admin = read_norm(ADMIN);
    let mut needles: Vec<&str> = vec!["| `tools` |", "GET /admin/registry/capabilities/:name/tools"];
    needles.extend(DOC_TEXTS);
    needles.extend(["checked_at", "changed_at", "collision", "reserved_name", "`{}` equals absent", "replaces the whole manifest", "a second PUT before the next probe"]);
    assert_mentions("ADMIN-API.md", &admin, &needles);
    // The two refusals appear in the implementation's order, searching from the `tools` row.
    let row = &admin[admin.find("| `tools` |").unwrap()..];
    let pins = row.find("tools.pins names").expect("pins refusal");
    let descs = row.find("tools.descriptions names").expect("descriptions refusal");
    assert!(pins < descs, "pins are checked before descriptions");
}

#[test]
fn the_documented_templates_match_the_validation_and_gateway_sources() {
    let src = read_raw("crates/coordinator/src/admin/validation.rs");
    let missing: Vec<&&str> = SOURCE_TEXTS.iter().filter(|t| !src.contains(**t)).collect();
    assert!(missing.is_empty(), "validation.rs no longer formats: {missing:?}");
    // Each documented template is derived mechanically into the source format string, so a doc-only rename fails.
    for doc in DOC_TEXTS.iter().filter(|d| d.contains(' ')) {
        let derived = doc.replace("<sha256>", "{}").replace("approval_tools item <name>", "{field} item {i}").replace("parallel_tools item <name>", "{field} item {i}").replace("<name>", "{name}");
        assert!(src.contains(&derived), "documented text `{doc}` has no source format `{derived}` in validation.rs");
    }
    let gw = read_raw("crates/coordinator/src/gateway/error.rs");
    assert!(gw.contains("tool_not_allowed: the capability does not expose this tool"), "gateway/error.rs message for ToolNotAllowed changed");
    assert!(gw.contains("tool_pin_unverified:"), "gateway/error.rs ToolPinUnverified message changed");
}

#[test]
fn the_vector_in_the_guide_is_the_one_the_unit_test_pins() {
    let unit = read_raw("crates/coordinator/src/capability/tool_policy.rs");
    assert!(unit.contains(VECTOR_DIGEST), "tool_policy.rs unit test no longer pins the documented digest");
    assert!(unit.contains(VECTOR_CANONICAL), "tool_policy.rs unit test no longer pins the documented canonical form");
}

#[test]
fn changelog_state_and_scenario_gaps_record_the_feature() {
    let changelog = read_norm("CHANGELOG.md");
    let released = &changelog[changelog.find("## [0.1.0]").expect("a 0.1.0 section")..];
    assert_mentions("CHANGELOG.md [0.1.0]", released, &["`tools`", "migration `0067`", "capability-author-guide.md", "Upgrade note: register `tools` only after every coordinator replica"]);
    let state = read_norm("docs/PROJECT-STATE.md");
    assert_mentions(
        "PROJECT-STATE.md",
        &state,
        &[
            "docs/specs/2026-11-09-v2-capability-tools.md", "crates/coordinator/src/capability/tool_policy.rs",
            "the admin view is the probe identity's listing", "replicas racing within one probe interval may each emit a drift audit",
            "pins hash name, description and `inputSchema` only", "per-user grant drops are not shown",
            "a pinned-tool gateway call refused `tool_pin_unverified` still spent its quota unit",
            "the surface reflects a PUT only after the next probe", "a tools-only PUT resets health",
            "Follow-ups: deny-list", "description size cap",
            "another coordinator replica may write a surface judged under the previous policy", "a later listing that restores it re-audits once",
            "Upgrade note: register `tools` only after every coordinator replica runs this release",
        ],
    );
    let gaps = read_norm("docs/scenario-gaps.md");
    assert!(!gaps.contains("no tool-drift control (medium-high)"), "scenario-gaps.md #10 must no longer list tool-drift control as missing");
}

#[test]
fn the_install_guide_lists_the_registry_tools_command() {
    let install = read_norm("docs/INSTALL.md");
    assert!(install.contains("registry tools"), "INSTALL.md lists the admin commands; add `registry tools <name>`");
}

fn between<'a>(src: &'a str, start: &str) -> &'a str {
    let i = src.find(start).unwrap_or_else(|| panic!("source no longer has `{start}`"));
    &src[i + start.len()..]
}
fn leading_number(s: &str) -> u64 {
    s.trim_start().chars().take_while(|c| c.is_ascii_digit()).collect::<String>().parse().expect("a number")
}

#[test]
fn documented_numbers_and_formats_match_the_code() {
    let s = section();
    let admin = read_norm(ADMIN);
    // The pin-check listing bound.
    let mcp = read_raw("crates/coordinator/src/capability/mcp.rs");
    let secs = leading_number(between(&mcp, "pub const LIST_TOOLS_DEADLINE: Duration = Duration::from_secs("));
    let phrase = format!("longer than {secs} seconds");
    assert!(s.contains(&phrase), "guide 5k-2 must say `{phrase}` (LIST_TOOLS_DEADLINE)");
    assert!(admin.contains(&format!("took over {secs} seconds")), "ADMIN-API.md must say `took over {secs} seconds` (LIST_TOOLS_DEADLINE)");
    // The description length: schema maxLength, the surface cut, and both docs.
    let schema = read_raw("crates/proto/schemas/manifest-capability.schema.json");
    let max_len = leading_number(between(between(&schema, "\"descriptions\": {"), "\"maxLength\":"));
    let policy = read_raw("crates/coordinator/src/capability/tool_policy.rs");
    let cut = leading_number(between(&policy, "pub const SURFACE_DESCRIPTION_MAX_CHARS: usize ="));
    assert_eq!(max_len, cut, "schema maxLength and the surface cut differ");
    assert!(s.contains(&format!("1 to {max_len} characters")) && s.contains(&format!("cuts them to {cut} characters")), "guide 5k-2 description length");
    assert!(admin.contains(&format!("cut to {cut} characters")), "ADMIN-API.md description cut");
    // The allow cap.
    let allow = between(&schema, "\"allow\": {");
    let max_items = leading_number(between(allow, "\"maxItems\":"));
    assert!(s.contains(&format!("at most {max_items} unique names")), "guide 5k-2 allow cap");
    // The drift reason format.
    let probe = read_raw("crates/coordinator/src/capability/probe.rs");
    assert!(probe.contains("\"capability.tool_drift tool={} expected={} seen={}\""), "probe.rs drift reason format changed");
    let doc_fmt = "capability.tool_drift tool=<name> expected=<pin> seen=<sha256>";
    assert!(s.contains(doc_fmt) && admin.contains(doc_fmt), "docs must show `{doc_fmt}`");
}

#[test]
fn the_accepted_limits_are_stated_in_the_guide_and_the_admin_api() {
    let s = section();
    let admin = read_norm(ADMIN);
    for (name, phrase) in [
        ("surface cleared by any PUT", "re-audits a still-wrong pin once"),
        ("first entry verified", "verifies the first entry of that name in the listing as fetched"),
        ("time of check", "time-of-check to time-of-use"),
        ("quota before verification", "quota is taken before verification"),
        ("audit write loss", "that audit is lost"),
        ("collisions not shown", "not shown in the admin view"),
        ("replica writes under the previous policy", "another coordinator replica may write a surface judged under the previous policy"),
        ("partial listing re-audit", "a later listing that restores it re-audits once"),
    ] {
        assert!(s.contains(phrase), "guide 5k-2 limit `{name}` missing: {phrase}");
        assert!(admin.contains(phrase), "ADMIN-API.md limit `{name}` missing: {phrase}");
    }
    for doc in [&s, &admin] {
        assert!(doc.contains("other than `*`"), "the approval/parallel warning skips `*`");
    }
}

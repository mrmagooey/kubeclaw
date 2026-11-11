//! Docs gate for the reply guard's review of rich output (docs/specs/2026-11-10-v2-reply-guard-rich.md section 9). No cluster: string presence in
//! the shipped docs, whitespace-normalised, plus the warning and fixed-text templates compared with the sources that format them and the
//! documented numbers compared with the constants.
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
const REPLY_HEADING: &str = "## 5n-2. Reply hooks: vetoing or rewriting the reply";
const MANDATORY_HEADING: &str = "## 5n-4. Mandatory scope: `hook_config.scope`";
const PLAIN: &str = "on_turn_reply without include_rich: attachments and links in replies are delivered without this guard's review";
const MANDATORY: &str = "mandatory on_turn_reply without include_rich: attachments and links in replies bypass this mandatory review";
const FIXED: &str = "<cap>: attachments and links withheld";

fn section(heading: &str) -> String {
    let guide = read_raw(GUIDE);
    let start = guide.find(heading).unwrap_or_else(|| panic!("the guide has no `{heading}`"));
    let rest = &guide[start..];
    let tail = &rest[heading.len()..];
    let end = heading.len() + tail.find("\n## ").expect("a level-2 heading follows");
    rest[..end].split_whitespace().collect::<Vec<_>>().join(" ")
}

#[test]
fn the_reply_hook_section_documents_the_member_the_payload_the_budget_and_the_verdict() {
    let s = section(REPLY_HEADING);
    assert_mentions(
        "guide 5n-2",
        &s,
        &[
            "sets `include_rich: true` on its `hook_config` entry", "Its arguments then gain a `rich` member", "`source`", "`\"tool\"`", "`\"task\"`", "`mimeType`", "`sha256`", "lowercase hex", "standard base64",
            "`data_omitted: true`", "both arrays", "bound task files, then tool attachments, then links", "not the position on the delivered message",
            "superset", "4 MiB", "64 KiB", "three quarters", "the walk continues", "A partial item is never sent",
            "_meta[\"kubeclaw/drop_rich\"]", "accepted from any reply guard", FIXED, "`reply_rich_dropped`", "one row per guard that set `drop_rich`",
            "persisted as a pass", "never stored", "stays bound to the conversation", "outranks `drop_rich`", "ignored on a response that denies",
            "handles for omitted items are not built", "a closed guard withholds the reply", "https://example.com/source",
            PLAIN, MANDATORY,
        ],
    );
    assert!(!s.contains("Staged attachments and links are dropped (the hook judged text only)."), "the old History sentence must be replaced");
}

#[test]
fn the_capability_server_guide_lists_the_member_the_argument_and_drop_rich() {
    let g = read_norm("docs/capability-server-guide.md");
    assert_mentions("capability-server-guide.md", &g, &["`include_rich`", "`rich`", "kubeclaw/drop_rich", "author guide 5n-2"]);
    assert!(
        !g.contains("(`\"\"` when the model produced only rich output); with `include_text` also `text`."),
        "the on_turn_reply arguments sentence still ignores rich"
    );
}

#[test]
fn the_mandatory_section_and_install_guide_recommend_include_rich() {
    let m = section(MANDATORY_HEADING);
    assert_mentions("guide 5n-4", &m, &["Set `include_rich` to `true` so the guard also reviews attachments and links", "unreviewed", MANDATORY]);
    let install = read_norm("docs/INSTALL.md");
    assert_mentions(
        "INSTALL.md",
        &install,
        &[
            "\"include_rich\": true", "unreviewed by design", "admin registry hook include_rich widened", "(it then receives `rich`;", "a guard may answer `_meta[\"kubeclaw/drop_rich\"]: true` to deliver the text",
            "hook_config: {\"kubeclaw.on_turn_reply\": {\"scope\": \"all\", \"on_error\": \"closed\", \"include_rich\": true, \"budget_secs\": 10}}",
        ],
    );
}

#[test]
fn the_admin_api_documents_the_member_the_refusal_the_warnings_and_the_log() {
    let admin = read_norm("docs/ADMIN-API.md");
    assert_mentions(
        "ADMIN-API.md",
        &admin,
        &[
            "`include_rich`", "hook_config include_rich is only allowed on kubeclaw.on_turn_reply, not {hook}", PLAIN, MANDATORY,
            "admin registry hook include_rich widened", "a non-boolean `include_rich`",
        ],
    );
}

#[test]
fn the_documented_strings_match_the_sources_that_produce_them() {
    let validation = read_raw("crates/coordinator/src/admin/validation.rs");
    for t in [PLAIN, MANDATORY, "hook_config include_rich is only allowed on {}, not {}"] {
        assert!(validation.contains(t), "validation.rs no longer formats `{t}`");
    }
    let hooks = read_raw("crates/coordinator/src/turn/hooks.rs");
    assert!(hooks.contains("pub const DROP_RICH_META_KEY: &str = \"kubeclaw/drop_rich\";"), "hooks.rs drop_rich key changed");
    assert!(hooks.contains("pub const REPLY_RICH_WITHHELD: &str = \"attachments and links withheld\";"), "hooks.rs fixed text changed");
    assert!(hooks.contains("format!(\"{capability}: {REPLY_RICH_WITHHELD}\")"), "hooks.rs fixed text form changed");
    assert!(hooks.contains("GuardReason::ReplyRichDropped => \"reply_rich_dropped\""), "hooks.rs audit reason changed");
    let audit = read_raw("crates/store/src/audit.rs");
    assert!(audit.contains("\"reply_rich_dropped\""), "store audit no longer maps reply_rich_dropped to allow");
    let store_test = read_raw("crates/store/tests/guard_audit.rs");
    assert!(store_test.contains("\"reply_rich_dropped\""), "the store audit test no longer pins reply_rich_dropped");
    let routes = read_raw("crates/coordinator/src/admin/registry_routes.rs");
    assert!(routes.contains("\"admin registry hook include_rich widened\""), "the widening log text changed");
    let echo = read_raw("reference/capability-echo/src/main.rs");
    assert!(echo.contains("https://example.com/source") && echo.contains("kubeclaw/drop_rich"), "the echo vehicle lost its rich triggers");
}

#[test]
fn documented_numbers_match_the_code_and_the_schema() {
    let s = section(REPLY_HEADING);
    let rich = read_raw("crates/coordinator/src/turn/reply_rich.rs");
    assert!(rich.contains("pub const REPLY_RICH_RAW_BUDGET_BYTES: usize = 4 * 1024 * 1024;"));
    assert!(rich.contains("pub const REPLY_RICH_ENVELOPE_MARGIN_BYTES: usize = 64 * 1024;"));
    let hooks = read_raw("crates/coordinator/src/turn/hooks.rs");
    assert!(hooks.contains("pub const MAX_INLINE_CONTENT_BYTES: usize = 8 * 1024 * 1024;"));
    assert!(s.contains("8 MiB"), "the guide names the inline ceiling");
    let schema = read_raw("crates/proto/schemas/hook-on-turn-reply-args.schema.json");
    for needle in ["\"rich\"", "\"data_omitted\"", "\"source\"", "\"enum\": [\"tool\", \"task\"]", "\"maxItems\": 10", "\"maxItems\": 20"] {
        assert!(schema.contains(needle), "the args schema lost `{needle}`");
    }
    let manifest = read_raw("crates/proto/schemas/manifest-capability.schema.json");
    assert!(manifest.contains("\"include_rich\""), "the manifest schema lost include_rich");
}

#[test]
fn changelog_state_and_scenario_gaps_record_the_feature() {
    let changelog = read_norm("CHANGELOG.md");
    let released = &changelog[changelog.find("## [0.1.0]").expect("a 0.1.0 section")..];
    assert_mentions(
        "CHANGELOG.md [0.1.0]",
        released,
        &["`hook_config.include_rich`", "_meta[\"kubeclaw/drop_rich\"]", "`reply_rich_dropped`", "capability-author-guide.md", "docs/specs/2026-11-10-v2-reply-guard-rich.md", "only after every coordinator replica runs this release"],
    );
    let state = read_norm("docs/PROJECT-STATE.md");
    assert_mentions(
        "PROJECT-STATE.md",
        &state,
        &[
            "From the reply-guard rich review", "docs/specs/2026-11-10-v2-reply-guard-rich.md", "crates/coordinator/src/turn/reply_rich.rs",
            "cannot see the bytes of an item the budget omitted", "the budget is per row", "at most 8 MiB is read per turn",
            "a guard cannot drop one item and keep the others", "a fail-open guard whose bound blob could not be read",
            "Follow-ups: handles for over-budget items", "a per-item drop verdict",
        ],
    );
    let gaps = read_norm("docs/scenario-gaps.md");
    assert!(!gaps.contains("- (medium) Rich output (attachments, links) is not reviewed"), "scenario-gaps.md item 5 must be struck");
    assert!(gaps.contains("docs/specs/2026-11-10-v2-reply-guard-rich.md"), "scenario-gaps.md must point at the spec");
}

#[test]
fn the_accepted_limits_are_stated_in_the_guide() {
    let s = section(REPLY_HEADING);
    for (name, phrase) in [
        ("omitted bytes", "cannot see the bytes of an item the budget omitted"),
        ("per-row budget", "budget is per row"),
        ("all or nothing", "cannot drop one item and keep the others"),
        ("fail-open read failure", "fail-open guard whose bound blob could not be read"),
        ("superset", "sees a superset of what a channel delivers"),
    ] {
        assert!(s.contains(phrase), "guide 5n-2 limit `{name}` missing: {phrase}");
    }
}

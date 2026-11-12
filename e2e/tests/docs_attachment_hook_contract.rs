//! Docs gate for the attachment-hook contract update (#122 #123 #124 #125 #130 #131 #132 #145 #146 #147). No cluster:
//! sentence-level string presence in the shipped docs, whitespace-normalised, plus the stale phrases that must be gone.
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
/// The text from `start` up to the next `## ` heading (or the end).
fn section<'a>(doc: &'a str, start: &str) -> &'a str {
    let at = doc
        .find(start)
        .unwrap_or_else(|| panic!("no section starting {start:?}"));
    let rest = &doc[at + start.len()..];
    &doc[at..at + start.len() + rest.find(" ## ").unwrap_or(rest.len())]
}

const AG: &str = "docs/capability-author-guide.md";
const SG: &str = "docs/capability-server-guide.md";
const CA: &str = "docs/channel-adapter-guide.md";

#[test]
fn the_author_guide_section_documents_the_attachment_hook() {
    let guide = read_norm(AG);
    let s = section(&guide, "## 5n. Writing an attachment hook");
    assert_mentions("guide 5n", s, &[
        "`kubeclaw.on_attachment` is the preferred one and `kubeclaw/on_attachment` stays accepted",
        "Declaring both spellings of the same hook is a 400",
        "The coordinator calls your capability with the spelling you declared",
        "Any tool name that starts with `kubeclaw.` or `kubeclaw/` is never shown to the model and is refused on the gateway's `/mcp`",
        "the block's position (0-based) in the original inbound attachment list",
        "you see gaps",
        "Two attachments with identical bytes both carry the first name",
        "the field is absent otherwise",
        "`crates/proto/schemas/hook-on-attachment-args.schema.json`",
        "`hook-result.schema.json`",
        "`hook-lifecycle-args.schema.json`",
        "`hook_config`",
        "1 to 16 entries, each `type/*` or `type/subtype`, lowercase, no spaces, no parameters (`;`), not `*/*`",
        "a capability with no matching attachment is not called at all",
        "`budget_secs` (1 to 120",
        "The default is 10",
        "Each capability has its own budget",
        "A fail-open hook that times out drops only that capability's result",
        "A fail-closed `on_attachment` that times out fails the turn",
        "`{\"content\": [], \"isError\": false}`",
        "A result with no `content` at all is treated as empty by the coordinator",
        "ONE user-role message for your capability",
        "Injected content is not stored in the conversation",
        "at least one capability that was sent audio must return a text block with non-whitespace text",
        "`on_attachment` fails closed",
        "`on_turn_pre` and `on_turn_post` fail open",
        "`kubeclaw/user_message`",
        "truncates to 300 characters",
        "The user sees `<your capability name>: <message>` as the turn error",
        "the error code on the wire stays `turn_error`",
        "third-party text shown to the user as plain text",
        "The raw message is never logged above DEBUG",
        "The hook results are not persisted with the conversation, except text you retain (see \"Retaining text for later turns\")",
    ]);
}

#[test]
fn the_server_guide_documents_aliases_hook_config_and_per_capability_budgets() {
    let guide = read_norm(SG);
    assert_mentions("server guide", &guide, &[
        "the dotted form is preferred and the `kubeclaw/` form remains accepted",
        "A server may omit its hook tools from `tools/list`; hooks are called by name regardless",
        "the coordinator never shows any tool whose name starts with `kubeclaw.` or `kubeclaw/` to the model",
        "| `kubeclaw.on_attachment` |",
        "\"index\": <position in the original list>",
        "\"sha256\": \"<hex>\"",
        "**`hook_config`.**",
        "each call has its own timeout",
        "at most 120 s (the request cap)",
        "a fail-open hook drops only your result; other capabilities' results are kept",
        "counted per capability on what that capability receives",
        "A result with no `content` is treated as empty",
        "`_meta[\"kubeclaw/user_message\"]`",
    ]);
    assert!(
        !guide.contains("under one 10 s budget for the phase"),
        "the single phase budget is gone: budgets are per capability"
    );
}

#[test]
fn the_channel_guide_says_the_hook_message_is_plain_text() {
    let guide = read_norm(CA);
    assert_mentions(
        "channel guide",
        &guide,
        &[
            "the `turn_error` `message` is `<capability name>: <text>`",
            "That text is third-party plain text",
            "Render it as plain text, never as markup",
            "do not turn a URL in it into a trusted link",
        ],
    );
}

#[test]
fn no_doc_still_claims_a_single_phase_budget() {
    for rel in [AG, SG, CA] {
        let doc = read_norm(rel);
        assert!(
            !doc.contains("one 10 s budget for the phase"),
            "{rel} still describes the single phase budget"
        );
        assert!(
            !doc.contains("When the phase budget runs out"),
            "{rel} still describes the single phase budget"
        );
    }
}

#[test]
fn the_changelog_cites_every_issue_and_the_migration() {
    let log = read_raw("CHANGELOG.md");
    let top = &log[log.find("## [0.1.0]").expect("0.1.0 section")..];
    let top = &top[..top.find("\n## ").map(|i| i + 1).unwrap_or(top.len())];
    for n in [
        "#122", "#123", "#124", "#125", "#130", "#131", "#132", "#145", "#146", "#147",
    ] {
        assert!(top.contains(n), "the [0.1.0] section does not cite {n}");
    }
    assert!(
        top.contains("0048_capability_hook_config.sql"),
        "the migration is not named"
    );
}

#[test]
fn the_schema_files_the_docs_name_exist() {
    for f in [
        "hook-on-attachment-args",
        "hook-lifecycle-args",
        "hook-result",
    ] {
        let rel = format!("crates/proto/schemas/{f}.schema.json");
        assert!(
            repo_root().join(&rel).exists(),
            "{rel} is named in the docs but missing"
        );
    }
}

/// The first run of digits after the `=` of `pub const NAME` in a Rust source file.
fn const_number(rel: &str, name: &str) -> u64 {
    let src = read_raw(rel);
    let at = src
        .find(&format!("pub const {name}"))
        .unwrap_or_else(|| panic!("{rel} has no pub const {name}"));
    let rest = &src[at..];
    let decl = &rest[rest.find('=').expect("=")..rest.find(';').expect(";")];
    decl.chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .unwrap()
}

#[test]
fn the_documented_limits_match_the_code() {
    let guide = read_norm(AG);
    let s = section(&guide, "## 5n. Writing an attachment hook");
    let cap = const_number(
        "crates/coordinator/src/turn/hooks.rs",
        "USER_MESSAGE_MAX_CHARS",
    );
    assert_eq!(
        cap, 300,
        "the user_message cap changed: update the guide and this gate"
    );
    assert!(s.contains(&format!("truncates to {cap} characters")));
    let max = const_number("crates/store/src/hook_config.rs", "MAX_BUDGET_SECS");
    assert!(
        s.contains(&format!("`budget_secs` (1 to {max}")),
        "the guide's budget cap is not {max}"
    );
    let default = const_number("crates/store/src/hook_config.rs", "DEFAULT_BUDGET_SECS");
    assert!(
        s.contains(&format!("The default is {default}")),
        "the guide's default budget is not {default}"
    );
    let name = const_number(
        "crates/coordinator/src/turn/rich.rs",
        "MAX_ATTACHMENT_NAME_CHARS",
    );
    assert!(
        s.contains(&format!("at most {name} characters")),
        "the guide's name cap is not {name}"
    );
}

//! Docs gate for capability notices (docs/specs/2026-12-27-v2-capability-notices.md CN1 to CN33, mainly CN31 and CN32): the author
//! guide's `## 5o-2. Notices from your own clock` and its `uses` entry, INSTALL's `### Capability notices` and migration
//! `0130` subsections and metric row, the channel adapter guide's `/notices` paragraph, the changelog, PROJECT-STATE (status row,
//! "Current numbers", the narrowed no-routing statements and risks 605 to 608), the doc test list and the gate lists, the fixed
//! command texts and the `400` texts compared with the source constants, and the words the public docs avoid. No cluster: string
//! presence in the shipped docs, whitespace-normalised.
mod support_docs;
use support_docs::{
    assert_absent, assert_mentions, assert_table_row, highest_risk, normalise, read_norm, read_raw,
    repo_root,
};

const GUIDE: &str = "docs/capability-author-guide.md";
const INSTALL: &str = "docs/INSTALL.md";
const CHANNEL: &str = "docs/channel-adapter-guide.md";
const STATE: &str = "docs/PROJECT-STATE.md";
const GAPS: &str = "docs/scenario-gaps.md";
const SPEC: &str = "docs/specs/2026-12-27-v2-capability-notices.md";
const COMMAND_SRC: &str = "crates/coordinator/src/capability_notice.rs";
const ROUTE_SRC: &str = "crates/coordinator/src/gateway/notices.rs";
const ERROR_SRC: &str = "crates/coordinator/src/gateway/error.rs";
const SDK_SRC: &str = "crates/capability-sdk/src/gateway.rs";
const ROW_TITLE: &str = "| **Capability notices (capability notices)** |";
const BULLET: &str = "- **Capability notices (";

/// The route's `400` texts in the order the first fault is reported.
const BAD_REQUESTS: [&str; 6] = [
    "invalid_request_error: body is not valid JSON",
    "invalid_request_error: body must be a JSON object",
    "invalid_request_error: duplicate keys in the request body",
    "invalid_request_error: principal must be a UUID string",
    "invalid_request_error: text must be a string",
    "invalid_request_error: dedupe_key must be 1 to 128 printable ASCII characters",
];
const EMPTY_TEXT: &str = "invalid_text: text is empty after cleaning";
const RATE_LIMITED: &str =
    "rate_limited: at most 20 notices per user per capability per hour; see retry-after";
const TEXT_CONSTANTS: [(&str, &str); 15] = [
    ("`ON_NEW`", "ON_NEW"),
    ("`ON_RENEWED`", "ON_RENEWED"),
    ("`ON_MOVED`", "ON_MOVED"),
    ("`OFF_ONE`", "OFF_ONE"),
    ("`OFF_ALL`", "OFF_ALL"),
    ("`LIST_HEAD`", "LIST_HEAD"),
    ("`LIST_LINE` (here)", "LIST_LINE_HERE"),
    ("`LIST_LINE` (elsewhere)", "LIST_LINE_ELSEWHERE"),
    ("`LIST_MORE`", "LIST_MORE"),
    ("`LIST_NONE`", "LIST_NONE"),
    ("`USAGE`", "USAGE"),
    ("`REFUSED_ON_NOT_DIRECT`", "REFUSED_ON_NOT_DIRECT"),
    ("`REFUSED_LIST_NOT_DIRECT`", "REFUSED_LIST_NOT_DIRECT"),
    ("`REFUSED_UNVERIFIED`", "REFUSED_UNVERIFIED"),
    ("`REFUSED_NAME`", "REFUSED_NAME"),
];
const OUTCOMES: [&str; 6] = [
    "queued",
    "duplicate",
    "rate_limited",
    "not_granted",
    "invalid",
    "not_declared",
];
const RISK_HEADINGS: [&str; 4] = [
    "**Capability-written notices are unreviewed and the model never sees them (capability notices).**",
    "**A user can be talked into turning notices on (capability notices).**",
    "**A revoke or an expiry does not stop everything at once (capability notices).**",
    "**A capability learns who granted it, and direct and hook notices share one budget (capability notices).**",
];

/// The words are built from parts so that this file does not hold them as one literal.
fn joined(parts: &[&str]) -> String {
    parts.concat()
}

/// The text after `start` up to the next occurrence of `end` (or the end of the document).
fn between<'a>(doc: &'a str, start: &str, end: &str) -> &'a str {
    let from = doc.find(start).unwrap_or_else(|| panic!("no {start:?}"));
    let rest = &doc[from + start.len()..];
    let to = rest.find(end).unwrap_or(rest.len());
    &rest[..to]
}

fn guide_section(guide: &str) -> &str {
    between(guide, "## 5o-2. Notices from your own clock\n", "\n## ")
}

fn install_section(install: &str) -> &str {
    between(install, "### Capability notices\n", "\n## ")
}

fn install_upgrade(install: &str) -> &str {
    between(
        install,
        "### Upgrading to capability notices (migration 0130)\n",
        "\n### ",
    )
}

fn channel_paragraph(channel: &str) -> &str {
    between(
        channel,
        "**`/notices` (notices from a capability).**",
        "\n\n**Retraction versus `Redact`.**",
    )
}

fn risk_line(raw: &str, n: u32) -> String {
    let prefix = format!("{n}. **");
    raw.lines()
        .find(|l| l.starts_with(&prefix))
        .unwrap_or_else(|| panic!("no risk {n}"))
        .to_string()
}

/// The numbers of the four risks, read from the file by their exact headings.
fn risk_numbers(raw: &str) -> [u32; 4] {
    let mut out = [0; 4];
    for (i, heading) in RISK_HEADINGS.iter().enumerate() {
        let line = raw
            .lines()
            .find(|l| {
                l.split_once(". ")
                    .is_some_and(|(n, rest)| n.parse::<u32>().is_ok() && rest.starts_with(heading))
            })
            .unwrap_or_else(|| panic!("no risk headed {heading}"));
        out[i] = line.split_once(". ").unwrap().0.parse().unwrap();
    }
    out
}

fn changelog_unreleased(log: &str) -> &str {
    let from = log.find("## [Unreleased]").expect("Unreleased");
    let rest = &log[from + 5..];
    let to = rest.find("\n## [").unwrap_or(rest.len());
    &log[from..from + 5 + to]
}

/// The first string literal after `marker` in `src` (escapes resolved, the break of a wrapped literal skipped).
fn literal_after(src: &str, marker: &str) -> String {
    let at = src.find(marker).unwrap_or_else(|| panic!("no {marker:?}"));
    let rest = &src[at..];
    let open = rest.find('"').expect("literal start") + 1;
    let mut out = String::new();
    let mut chars = rest[open..].chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return out,
            '\\' => out.push(chars.next().expect("escape")),
            c => out.push(c),
        }
    }
    panic!("unterminated literal after {marker:?}");
}

/// The number a `const NAME: <type> = <n>;` declaration of `src` holds.
fn const_number(src: &str, name: &str) -> u64 {
    let at = src
        .find(&format!("const {name}:"))
        .unwrap_or_else(|| panic!("no const {name}"));
    let rest = &src[at..];
    let eq = rest.find('=').expect("=") + 1;
    let end = rest.find(';').expect(";");
    rest[eq..end]
        .trim()
        .replace('_', "")
        .parse()
        .expect("number")
}

#[test]
fn the_guide_documents_the_notice_route_and_the_uses_entry() {
    let guide = read_raw(GUIDE);
    let section = normalise(guide_section(&guide));
    assert_mentions(
        "## 5o-2",
        &section,
        &[
            "It can still send a user a short plain-text message, once that user has switched it on.",
            "(1) The operator opts you in: your manifest declares `uses.notices: true`",
            "(2) The user is in your scope: they hold `invoke capability:<name>`",
            "(3) The user switched it on themselves: in a direct conversation they send `/notices on <your name>`.",
            "so no model, tool result, hook or capability can create a grant",
            "A grant lasts 90 days and is renewed by the same command.",
            "A capability named `all` cannot be granted.",
            "POST <gateway route>/v1/notices",
            "{\"principal\": \"<uuid>\", \"text\": \"<string>\", \"dedupe_key\": \"<string, optional>\"}",
            "never shown to the model",
            "cut to 500 characters and sent as `<capability>: <text>`",
            "1 to 128 printable ASCII characters",
            "The body is read up to 4 KiB.",
            "`403 not_declared`",
            "`403 wrong_kind`",
            "and for the nil UUID and any service principal id.",
            "- `401` for a missing, bad or revoked token. - `429 concurrency_cap` when the gateway's permits for this route are taken (the permit is taken as soon as the token verifies, before the checks below). - `403` for a wrong-kind token",
            "The empty `404` (no body, no audit row)",
            "It is the same answer for all of them, on purpose.",
            "`202 {\"status\":\"duplicate\"}`",
            "`202 {\"status\":\"queued\"}`",
            "`Cache-Control: no-store`",
            "`Retry-After` in whole seconds from 1 to 3600",
            "A `202` means queued, not delivered",
            "Rows are remembered for 24 hours",
            "A `404` means ask the user.",
            "Expiry is silent",
            "at most 20 notices per user per capability per rolling hour, shared across your hooks and your direct sends",
            "`notice_granted`",
            "`notice_revoked`",
            "`kubeclaw_capability_sdk::gateway`",
            "`Notices::new(http, gateway_url, service_token)`",
            "`NoticeStatus::Queued`",
            "`NoticeStatus::Duplicate`",
            "`GatewayError::NotGranted`",
            "`GatewayError::RateLimited`",
            "`GatewayError::Refused`",
            "`set_service_token`",
            "A direct notice reaches only the conversation the user chose",
            "`send_notice`",
            "`KUBECLAW_ECHO_TEST_TOOLS=1`",
        ],
    );
    for text in BAD_REQUESTS.iter().chain([&EMPTY_TEXT, &RATE_LIMITED]) {
        assert_mentions("## 5o-2", &section, &[&format!("`{text}`")]);
    }
    // The section sits right after the hook notice section, before the subagent section.
    let hook = guide
        .find("## 5o-1. Notices: telling the user\n")
        .expect("5o-1");
    let own = guide
        .find("## 5o-2. Notices from your own clock\n")
        .expect("5o-2");
    let agents = guide
        .find("## 5p. Subagents (`kubeclaw/run_agent`, `kubeclaw/start_agent`)")
        .expect("5p");
    assert!(hook < own && own < agents, "5o-2 sits between 5o-1 and 5p");
    // The `uses` entry exists once and is refined, not duplicated.
    let all = normalise(&guide);
    assert_eq!(
        guide.matches("- `notices`: boolean").count(),
        1,
        "one `notices` entry in the uses list"
    );
    assert_mentions(
        GUIDE,
        &all,
        &[
            "\"tasks\": true, \"notices\": true,",
            "- `notices`: boolean, capabilities only (a tool manifest cannot): allows `POST /v1/notices` with your own service token (section 5o-2)",
            "Declaring it grants nothing by itself",
            "It mints no delegation.",
            "`tasks`, `notices`, `exports` (booleans)",
        ],
    );
    // The hook notice limits keep their sentences and gain the exception after them; 5j says the same.
    assert_mentions(
        GUIDE,
        &all,
        &[
            "Same conversation only: a notice cannot reach the user on another channel or conversation, because there is no principal-to-channel routing. The one exception is a direct notice (section 5o-2): it goes to the one conversation the user chose when they switched notices on, never to another.",
            "A capability that works on its own clock can send a direct notice (section 5o-2) only to a user who switched it on, and only to the one conversation that user chose",
        ],
    );
}

#[test]
fn install_documents_the_notices_the_upgrade_and_the_metric() {
    let install = read_raw(INSTALL);
    let section = normalise(install_section(&install));
    assert_mentions(
        "### Capability notices",
        &section,
        &[
            "`POST /v1/notices`",
            "(1) The operator registers the capability with `uses.notices: true`",
            "(2) The user holds `invoke capability:<name>` at the channel the grant points to",
            "(3) The user sent `/notices on <capability>` themselves.",
            "The command is consumed before the model",
            "A message over 160 bytes is ordinary text.",
            "The name `all` cannot be granted.",
            "`notices_refused`",
            "`identity_unavailable`",
            "A grant lasts 90 days (`NOTICE_GRANT_DAYS`, a constant, not configurable)",
            "Expiry is decided by the database clock and is silent",
            "A body is read up to 4 KiB",
            "The 20 per user per capability per rolling hour of \"Hook notices\" is shared with the hook route",
            "A dedupe key is remembered for at most 24 hours.",
            "is one empty `404` with no audit row",
            "`notice_granted` and a revoke `notice_revoked`",
            "resource `notice-grant:<capability>`, verb `invoke`, verdict `allow`, `via` `self`",
            "No audit row carries text.",
            "re-checks that the grant exists",
            "One delivery already past the worker's grant check can still follow a revoke",
            "`403 not_declared`",
            "Erasing a person deletes their grants and queued notices",
            "erasing a conversation deletes the grants that point at it",
            "deleting a capability deletes the grants of that name",
            "A grant whose destination channel instance was deleted stays until it expires or the user turns it off",
            "A restored dump brings grants back like any other row.",
            "No environment variable, RBAC rule, network rule, chart value or loop",
            "`kubeclaw_capability_notices_total{outcome}`",
        ],
    );
    let upgrade = normalise(install_upgrade(&install));
    assert_mentions(
        "### Upgrading to capability notices (migration 0130)",
        &upgrade,
        &[
            "Migration `0130_notice_grant.sql` adds one table, `notice_grant`",
            "**This release is a `stop` release**",
            "scale the coordinator to 0, apply, scale up",
            "(1) Upgrade EVERY coordinator replica first.",
            "(2) Only then register a capability manifest that declares `uses.notices`",
            "an older replica does not have the route and answers `404 not_found: unknown path`",
            "Rolling back is the pre-upgrade dump",
        ],
    );
    let all = normalise(&install);
    assert_mentions(
        INSTALL,
        &all,
        &[
            "and the user's notice grants (`notice_grant`, \"Capability notices\"; the queued direct notices are the `hook_notice` rows of the user);",
            "it also deletes the notice grants whose destination is that conversation, \"Capability notices\")",
        ],
    );
    let metric = install
        .lines()
        .find(|l| l.starts_with("| `kubeclaw_capability_notices_total{outcome}` |"))
        .expect("the metrics row");
    for outcome in OUTCOMES {
        assert!(
            metric.contains(&format!("`{outcome}`")),
            "the metric row lacks outcome {outcome}"
        );
    }
    assert_table_row(
        INSTALL,
        &install,
        "| `kubeclaw_capability_notices_total{outcome}` | counter |",
    );
    assert!(
        install.find("### Hook notices\n") < install.find("### Capability notices\n"),
        "Capability notices sits after Hook notices"
    );
}

#[test]
fn the_channel_guide_names_the_command_and_the_grant_delivery() {
    let channel = read_raw(CHANNEL);
    let paragraph = normalise(channel_paragraph(&channel));
    assert_mentions(
        CHANNEL,
        &paragraph,
        &[
            "consumes the whole message `/notices` (or `/notices@<botname>`, case-insensitive) before the model",
            "`on <capability>`, `off <capability>` and `off all`",
            "`on` and the list are answered only in a DIRECT conversation",
            "`off` works in any conversation",
            "Keep the command unmodified",
            "show the reply",
            "`Error` with code `notices_refused`",
            "unsolicited Ends (section 11)",
        ],
    );
    assert_mentions(
        CHANNEL,
        &normalise(&channel),
        &[
            "A capability's text can now also arrive from a user's own grant (`/notices on <capability>`, below)",
        ],
    );
}

#[test]
fn project_state_has_the_row_the_bullet_the_statements_and_the_four_risks() {
    let raw = read_raw(STATE);
    let numbers = risk_numbers(&raw);
    assert_eq!(
        numbers,
        [numbers[0], numbers[0] + 1, numbers[0] + 2, numbers[0] + 3],
        "the four risks are consecutive, in the order of the spec"
    );
    assert!(
        highest_risk(&raw) >= numbers[3],
        "the last of the four is not above the highest accepted risk"
    );
    let needles: [&[&str]; 4] = [
        &[
            "A direct notice is text the capability chose, at a time it chose, with no turn that triggered it.",
            "the carve-out of hook notices extends to this source",
            "the model never sees it",
            "a reply the user types to it reaches a model that has no context for it",
            "the three locks",
            "the 500 character cap",
            "the 90 day expiry",
        ],
        &[
            "a model, a tool result or another person can ask the user to send it, as they can for `/secret`",
            "The reply states what was granted, where, until when and how to stop.",
        ],
        &[
            "One delivery already past the worker's grant check can follow a revoke",
            "Expiry is silent",
            "A grant whose destination channel instance was deleted stays until it expires or the user turns it off.",
            "come back with a restored dump",
        ],
        &[
            "`202` or `429` means yes, the empty `404` means no, expired, revoked or out of scope",
            "That is the consent signal itself and no other user data is returned.",
            "share one budget",
        ],
    ];
    for (i, n) in numbers.iter().enumerate() {
        let line = normalise(&risk_line(&raw, *n));
        for needle in needles[i] {
            assert!(
                line.contains(&normalise(needle)),
                "risk {n} lacks {needle:?}: {line}"
            );
        }
        assert!(
            line.contains("(capability notices)"),
            "risk {n} names the feature"
        );
    }
    assert_table_row(STATE, &raw, ROW_TITLE);
    let row = raw
        .lines()
        .find(|l| l.starts_with(ROW_TITLE))
        .expect("status row");
    for needle in [
        "docs/specs/2026-12-27-v2-capability-notices.md",
        "`POST /v1/notices`",
        "`uses.notices`",
        "`/notices on <capability>`",
        "`notice_grant`, migration `0130`",
        "the empty `404` for every no-grant cause (no audit row)",
        "`Retry-After` up to 3600 s",
        "`notice_granted` and `notice_revoked`",
        "`Notices` client with `GatewayError::NotGranted`",
        "`kubeclaw_capability_notices_total{outcome}`",
        "`POST /v1/notices` is not in OpenAPI or ADMIN-API",
        "`docs/openapi.json` gains only the manifest property `notices`",
        "the user routes to list and turn off grants came later",
        "Risks 605 to 608",
    ] {
        assert!(
            normalise(row).contains(&normalise(needle)),
            "the status row lacks {needle:?}"
        );
    }
    let bullet = raw
        .lines()
        .find(|l| l.starts_with(BULLET))
        .expect("Current numbers bullet");
    for needle in [
        "docs/specs/2026-12-27-v2-capability-notices.md",
        "one migration (`0130_notice_grant.sql`, a `stop` release)",
        "no new environment variable",
        "one gateway route (`POST /v1/notices`",
        "one chat command (`/notices`)",
        "one metric (`kubeclaw_capability_notices_total{outcome}`)",
        "`docs/openapi.json` gains only the manifest property `notices`",
        "highest accepted risk 608",
    ] {
        assert!(
            normalise(bullet).contains(&normalise(needle)),
            "the bullet lacks {needle:?}"
        );
    }
    assert_eq!(
        numbers[3], 608,
        "the pin of the highest risk moved with this change"
    );
    // The no-routing statements keep their sentences and gain the exception after them.
    assert_mentions(
        STATE,
        &normalise(&raw),
        &[
            "- No principal-to-channel routing: a user cannot be notified on their other chat channels.",
            "can also send that user a notice with `POST /v1/notices`, to the one conversation the user chose; there is still no routing from a user to any other channel.",
            "- Same conversation only; principal-to-channel routing is a separate product decision. The exception is a direct notice, which goes only to the conversation the user chose when they switched notices on.",
        ],
    );
    assert_mentions(
        GAPS,
        &read_norm(GAPS),
        &[
            "(no principal-to-channel routing). A capability with no hook and no turn (a schedule, a webhook, a watch) reaches a user the same way only after that user switched it on with `/notices on <capability>`: `POST /v1/notices`",
        ],
    );
}

#[test]
fn the_changelog_doc_tests_and_gate_list_the_work() {
    let log = read_raw("CHANGELOG.md");
    let unreleased = changelog_unreleased(&log);
    let added = normalise(between(unreleased, "\n### Added\n", "\n### "));
    assert_mentions(
        "Added",
        &added,
        &[
            "- Manifest: `uses.notices` (capabilities only, a boolean)",
            "- Chat: the command `/notices` (the list), `/notices on <capability>`, `/notices off <capability>` and `/notices off all`, consumed before the model.",
            "- Capability gateway: `POST /v1/notices` sends a short plain-text notice",
            "Metric `kubeclaw_capability_notices_total{outcome}`.",
            "- SDK: `kubeclaw_capability_sdk::gateway::Notices` (`new`, `set_service_token`, `send`) with `Notice`, `NoticeStatus` and `GatewayError::NotGranted`",
            "- Operator change: the migration `0130_notice_grant.sql` (the table `notice_grant`). The release carries a migration, so it is a `stop` release in active mode",
            "Upgrade every replica before registering a manifest with `uses.notices`.",
        ],
    );
    assert_absent("[Unreleased]", unreleased, &["\n### API\n", "\n### SDK\n"]);
    assert_mentions(
        "docs/DOC-TESTS.md",
        &read_norm("docs/DOC-TESTS.md"),
        &[
            "`docs_capability_notices.rs`",
            "risks 605-608",
            "`Notices from your own clock`",
        ],
    );
    assert!(
        read_raw("e2e/gate/no-cluster.txt")
            .lines()
            .any(|l| l.trim() == "docs_capability_notices"),
        "docs_capability_notices is a no-cluster file"
    );
    assert!(
        read_raw("e2e/gate/baseline-durations.txt")
            .lines()
            .any(|l| l.split_whitespace().nth(1) == Some("docs_capability_notices")),
        "the baseline has a line for docs_capability_notices"
    );
}

#[test]
fn the_texts_equal_the_source_constants() {
    let install = read_raw(INSTALL);
    let section = install_section(&install);
    let src = read_raw(COMMAND_SRC);
    for (row_name, constant) in TEXT_CONSTANTS {
        let prefix = format!("| {row_name} | `");
        let row = section
            .lines()
            .find(|l| l.starts_with(&prefix))
            .unwrap_or_else(|| panic!("INSTALL has no table row for {row_name}"));
        let cell = row[prefix.len()..]
            .strip_suffix("` |")
            .unwrap_or_else(|| panic!("row of {row_name} does not end with a closed cell"));
        assert_eq!(
            cell,
            literal_after(&src, &format!("pub const {constant}:")),
            "INSTALL's text of {constant} equals the source constant"
        );
    }
    assert_eq!(
        section.lines().filter(|l| l.starts_with("| `")).count(),
        TEXT_CONSTANTS.len(),
        "the table holds exactly the fifteen texts"
    );
    assert_eq!(
        literal_after(&src, "pub const NOTICE_REFUSED_CODE:"),
        "notices_refused"
    );
    // The guide quotes the confirmation of a new grant.
    let on_new = literal_after(&src, "pub const ON_NEW:")
        .replace("{cap}", "<name>")
        .replace("{date}", "<date>");
    assert_mentions(
        GUIDE,
        &normalise(guide_section(&read_raw(GUIDE))),
        &[&format!("`{on_new}`")],
    );
    // The `400` texts, in the order the first fault is reported.
    let route = read_raw(ROUTE_SRC);
    let mut last = 0;
    for text in BAD_REQUESTS {
        let at = route
            .find(&format!("\"{text}\""))
            .unwrap_or_else(|| panic!("the route lacks {text:?}"));
        assert!(at > last, "{text:?} is reported in the documented order");
        last = at;
    }
    let error = read_raw(ERROR_SRC);
    for text in [EMPTY_TEXT, RATE_LIMITED] {
        assert!(
            error.contains(&format!("\"{text}\"")),
            "error.rs lacks {text:?}"
        );
    }
    // The limits the docs state.
    assert_eq!(const_number(&route, "NOTICE_BODY_CAP_BYTES"), 4096);
    assert_eq!(const_number(&src, "MAX_COMMAND_BYTES"), 160);
    assert_eq!(const_number(&src, "LIST_MAX_LINES"), 20);
    assert_eq!(
        const_number(
            &read_raw("crates/store/src/notice_grant.rs"),
            "NOTICE_GRANT_DAYS"
        ),
        90
    );
    assert_eq!(
        const_number(
            &read_raw("crates/store/src/hook_notice.rs"),
            "NOTICE_HOURLY_LIMIT"
        ),
        20
    );
    assert_eq!(
        const_number(
            &read_raw("crates/coordinator/src/turn/hooks.rs"),
            "NOTICE_MAX_CHARS"
        ),
        500
    );
    // The metric outcomes and the audit reasons.
    for outcome in OUTCOMES {
        assert!(
            route.contains(&format!("\"{outcome}\"")),
            "the route's metric has outcome {outcome}"
        );
    }
    assert!(route.contains("kubeclaw_capability_notices_total"));
    let grants = read_raw("crates/store/src/notice_grant.rs");
    for reason in ["notice_granted", "notice_revoked"] {
        assert!(
            grants.contains(&format!("\"{reason}\"")),
            "the store writes {reason}"
        );
    }
    // The SDK text and the retry cap.
    let sdk = read_raw(SDK_SRC);
    let not_granted = literal_after(&sdk, "GatewayError::NotGranted => f.write_str(");
    assert_mentions(
        GUIDE,
        &normalise(guide_section(&read_raw(GUIDE))),
        &[&format!("(\"{not_granted}\")")],
    );
    assert_eq!(const_number(&sdk, "MAX_NOTICE_RETRY_AFTER_SECS"), 3600);
    assert_eq!(const_number(&sdk, "MAX_RETRY_AFTER_SECS"), 60);
}

#[test]
fn openapi_and_admin_api_have_no_notices_route_and_the_specs_say_so() {
    let openapi = read_raw("docs/openapi.json");
    assert!(
        !openapi.contains("/v1/notices"),
        "openapi.json must not mention /v1/notices"
    );
    assert!(
        !openapi.contains("\"notice_grant\"") && !openapi.contains("/notices"),
        "openapi.json has no notices route or table"
    );
    assert!(
        openapi.contains("\"notices\": {"),
        "openapi.json gains the manifest property notices"
    );
    let admin = read_raw("docs/ADMIN-API.md");
    assert!(
        !admin.contains("/v1/notices") && !admin.contains("notice_grant"),
        "ADMIN-API.md must not mention the gateway notices route or the table name"
    );
    assert!(
        admin.contains("### GET /v1/notice-grants"),
        "ADMIN-API.md documents the user routes for notice grants, which are not the gateway route"
    );
    let spec = normalise(&read_raw(SPEC));
    assert_mentions(
        SPEC,
        &spec,
        &[
            "`docs/openapi.json` gains only the `notices` property of the manifest schema it embeds",
            "No admin route and no `/v1/notices` in OpenAPI or ADMIN-API",
            "The shared `refusal_capped` (`:187`) takes a per-call cap on the reported `Retry-After`",
        ],
    );
    assert_absent(
        SPEC,
        &spec,
        &[
            "The shared `refusal` (",
            "`docs/openapi.json` are unchanged",
            "Not touched: `docs/ADMIN-API.md`, `docs/openapi.json`",
        ],
    );
    let listing = read_norm("docs/specs/2026-12-27-v2-task-listing.md");
    assert_mentions(
        "task listing spec",
        &listing,
        &["post-processes the shared `refusal_capped` result"],
    );
    assert_absent(
        "task listing spec",
        &listing,
        &["the shared `refusal` result"],
    );
}

#[test]
fn the_new_text_avoids_the_words_identifiers_and_paths_public_docs_avoid() {
    let guide = read_raw(GUIDE);
    let install = read_raw(INSTALL);
    let channel = read_raw(CHANNEL);
    let state = read_raw(STATE);
    let gaps = read_raw(GAPS);
    let log = read_raw("CHANGELOG.md");
    let numbers = risk_numbers(&state);
    let texts: Vec<(&str, String)> = vec![
        ("guide section", guide_section(&guide).to_string()),
        (
            "guide uses entry",
            between(&guide, "- `notices`: boolean", "\n- ").to_string(),
        ),
        ("install notices", install_section(&install).to_string()),
        ("install upgrade", install_upgrade(&install).to_string()),
        (
            "install metric",
            install
                .lines()
                .find(|l| l.starts_with("| `kubeclaw_capability_notices_total{outcome}` |"))
                .expect("metric row")
                .to_string(),
        ),
        ("channel guide", channel_paragraph(&channel).to_string()),
        (
            "risks",
            numbers
                .iter()
                .map(|n| risk_line(&state, *n))
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        (
            "status row",
            state
                .lines()
                .find(|l| l.starts_with(ROW_TITLE))
                .expect("status row")
                .to_string(),
        ),
        (
            "bullet",
            state
                .lines()
                .find(|l| l.starts_with(BULLET))
                .expect("bullet")
                .to_string(),
        ),
        (
            "guide limits sentences",
            format!(
                "{}\n{}\n{}",
                between(
                    &guide,
                    "The one exception is a direct notice (section 5o-2)",
                    "A crash between"
                ),
                between(
                    &guide,
                    "A capability that works on its own clock can send a direct notice",
                    "\n- **"
                ),
                between(
                    &guide,
                    "**Accepted limits.** Same conversation only",
                    "A crash between"
                ),
            ),
        ),
        (
            "channel hook notice paragraph",
            between(&channel, "**A hook's notice.**", "\n\n").to_string(),
        ),
        (
            "state no-routing lines",
            state
                .lines()
                .filter(|l| {
                    l.starts_with("- No principal-to-channel routing:")
                        || l.starts_with("- Same conversation only;")
                })
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        (
            "scenario gaps",
            between(
                &gaps,
                "(no principal-to-channel routing). A capability with",
                "\n4. ",
            )
            .to_string(),
        ),
        (
            "changelog",
            between(
                changelog_unreleased(&log),
                "\n- Manifest: `uses.notices`",
                "\n### Changed",
            )
            .to_string(),
        ),
    ];
    let banned_phrases = [joined(&["por", "ter"]), joined(&["third", " ", "party"])];
    let banned_words = [
        joined(&["pro", "gramme"]),
        joined(&["cy", "cle"]),
        joined(&["cy", "cles"]),
        joined(&["ro", "und"]),
        joined(&["ro", "unds"]),
        joined(&["wa", "ve"]),
        joined(&["wa", "ves"]),
    ];
    let paths = [
        joined(&["/ho", "me/"]),
        joined(&[".super", "powers"]),
        joined(&["/t", "mp/"]),
    ];
    for (name, text) in texts {
        let lower = text.to_lowercase().replace('-', " ");
        for phrase in &banned_phrases {
            assert!(
                !lower.contains(phrase.as_str()),
                "{name} must not contain {phrase:?}"
            );
        }
        for p in &paths {
            assert!(
                !text.contains(p.as_str()),
                "{name} must not contain a local path: {p:?}"
            );
        }
        for token in text
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .filter(|t| !t.is_empty())
        {
            let t = token.to_lowercase();
            assert!(
                !banned_words.contains(&t),
                "{name} must not contain the word {t:?}"
            );
            let b: Vec<char> = token.chars().collect();
            assert!(
                !((b.len() == 2 || b.len() == 3)
                    && b[0].is_ascii_uppercase()
                    && b[1..].iter().all(char::is_ascii_digit)),
                "{name} must not contain the identifier {token:?}"
            );
        }
    }
}

fn has_requirement_id(text: &str) -> Option<String> {
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .find(|t| {
            t.strip_prefix("CN")
                .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
        })
        .map(str::to_string)
}

fn scan(dir: &std::path::Path, skip: &[&std::path::Path], out: &mut Vec<String>) {
    for entry in std::fs::read_dir(dir).expect("read_dir").flatten() {
        let path = entry.path();
        if skip.iter().any(|s| path.starts_with(s)) {
            continue;
        }
        if path.is_dir() {
            scan(&path, skip, out);
        } else if matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("rs" | "md" | "json" | "yaml" | "toml")
        ) {
            if let Ok(text) = std::fs::read_to_string(&path) {
                if let Some(id) = has_requirement_id(&text) {
                    out.push(format!("{}: {id}", path.display()));
                }
            }
        }
    }
}

#[test]
fn no_shipped_file_carries_a_requirement_id() {
    let root = repo_root();
    let specs = root.join("docs/specs");
    let mut found = Vec::new();
    scan(&root.join("docs"), &[specs.as_path()], &mut found);
    scan(&root.join("crates"), &[], &mut found);
    scan(&root.join("reference"), &[], &mut found);
    for file in ["CHANGELOG.md", "README.md"] {
        if let Ok(text) = std::fs::read_to_string(root.join(file)) {
            if let Some(id) = has_requirement_id(&text) {
                found.push(format!("{file}: {id}"));
            }
        }
    }
    assert!(
        found.is_empty(),
        "requirement ids outside the spec: {found:?}"
    );
}

#[test]
fn the_helpers_see_a_requirement_id() {
    assert_eq!(has_requirement_id("see CN5."), Some("CN5".into()));
    assert_eq!(has_requirement_id("CN and CNN1"), None);
}

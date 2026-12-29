//! Docs gate for the notice grants page (docs/specs/2026-12-28-v2-notice-grants-page.md NG1 to NG21, mainly NG10, NG20 and NG21):
//! ADMIN-API's `User notice grants` section, the access paragraph, the `approvals_key_required` and `via` text, the OpenAPI
//! paths and schema, the two texts compared with the source, the author guide and INSTALL sentences, the amended notices spec,
//! the changelog, PROJECT-STATE (status row, "Current numbers", no new risk), the doc test list and the gate lists, and the
//! words the public docs avoid. No cluster: string presence in the shipped docs, whitespace-normalised.
mod support_docs;
use support_docs::{
    assert_absent, assert_mentions, assert_table_row, highest_risk, normalise, read_norm, read_raw,
    repo_root, risk_exists,
};

const ADMIN: &str = "docs/ADMIN-API.md";
const GUIDE: &str = "docs/capability-author-guide.md";
const INSTALL: &str = "docs/INSTALL.md";
const STATE: &str = "docs/PROJECT-STATE.md";
const NOTICES_SPEC: &str = "docs/specs/2026-12-27-v2-capability-notices.md";
const GRANTS_SPEC: &str = "docs/specs/2026-12-28-v2-notice-grants-page.md";
const ROUTES_SRC: &str = "crates/coordinator/src/admin/notice_grant_routes.rs";
const ROW_TITLE: &str = "| **User notice grants (notice grants page)** |";
const BULLET: &str = "- **User notice grants (";

const ROUTES: [&str; 3] = [
    "GET /v1/notice-grants",
    "DELETE /v1/notice-grants/:capability",
    "DELETE /v1/notice-grants",
];
const KEYS: [&str; 5] = [
    "capability",
    "channel_instance",
    "conversation_ref",
    "created_at",
    "expires_at",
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

fn admin_section(admin: &str) -> &str {
    between(admin, "## User notice grants\n", "\n## ")
}

/// The first string literal that follows `marker` in `src` (escapes resolved).
fn literal_following(src: &str, marker: &str) -> String {
    let at = src.find(marker).unwrap_or_else(|| panic!("no {marker:?}"));
    let rest = &src[at + marker.len()..];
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

fn changelog_unreleased(log: &str) -> &str {
    let from = log.find("## [Unreleased]").expect("Unreleased");
    let rest = &log[from + 5..];
    let to = rest.find("\n## [").unwrap_or(rest.len());
    &log[from..from + 5 + to]
}

#[test]
fn admin_api_documents_the_three_routes() {
    let raw = read_raw(ADMIN);
    let section = normalise(admin_section(&raw));
    for route in ROUTES {
        assert!(
            raw.lines().any(|l| l == format!("### {route}")),
            "no heading for {route}"
        );
    }
    assert!(
        raw.find("## User approvals").expect("approvals")
            < raw.find("## User notice grants").expect("grants")
            && raw.find("## User notice grants").expect("grants")
                < raw.find("\n## Activity\n").expect("activity"),
        "the section sits after User approvals and before Activity"
    );
    assert_mentions(
        "User notice grants",
        &section,
        &[
            "`Authenticated`, handler-enforced (\"session or approvals key; own notice grants only\")",
            "a `kcak_` key created with `\"approvals\": true`",
            "Any other non-tool key is `403 approvals_key_required`",
            "a tool-scoped key is `403 key_scope`",
            "the anonymous principal are `401`",
            "Granting is chat only.",
            "There is no `POST`, `PUT` or `PATCH`: each is `405` with `Allow`.",
            "The API cannot create, renew or move a grant",
            "`400 invalid_capability`, `400 unknown_parameter`",
            "There is no `404` and no `409`",
            "with `via` `api`, in the transaction of the delete",
            "An expired or missing row writes nothing.",
            "The same revoke from chat has `via` `self`.",
            "the standard page `{\"items\": [...], \"next_cursor\": null}`",
            "in capability-name order",
            "`204` with no body whether or not a grant existed",
            "a row that had already expired is removed too",
            "`204` with no body whether or not any grant existed",
            "The word `all` is refused the same way",
            "The routes never create a grant and never touch hook notices.",
        ],
    );
    for key in KEYS {
        assert_mentions("User notice grants", &section, &[&format!("| `{key}` |")]);
    }
    let admin = normalise(&raw);
    assert_mentions(
        ADMIN,
        &admin,
        &[
            "the `/v1/notice-grants*` routes (see [User notice grants](#user-notice-grants)) show a user only their own notice grants and need a session or an approvals key",
            "and list and turn off the owner's own capability notices (see [User notice grants](#user-notice-grants))",
            "| `approvals_key_required` | 403 | - | the route needs an API key with the approvals flag (`/v1/approvals*` and `/v1/notice-grants*`) |",
            "or a notice revoke on `/v1/notice-grants`",
            "an approvals key, which the `/v1/approvals` routes and the `/v1/notice-grants` routes accept (see [User approvals](#user-approvals) and [User notice grants](#user-notice-grants))",
        ],
    );
    assert_absent(
        "User notice grants",
        &section,
        &[
            "/notices",
            "notice_grant",
            "grant through the API",
            "grants through the API",
            "grant it through the API",
        ],
    );
}

#[test]
fn openapi_declares_the_routes_and_the_schema() {
    let doc: serde_json::Value =
        serde_json::from_str(&read_raw("docs/openapi.json")).expect("json");
    let paths = &doc["paths"];
    assert!(paths["/v1/notice-grants"]["get"].is_object());
    assert!(paths["/v1/notice-grants"]["delete"].is_object());
    assert!(paths["/v1/notice-grants/{capability}"]["delete"].is_object());
    for method in ["post", "put", "patch"] {
        assert!(
            paths["/v1/notice-grants"][method].is_null(),
            "{method} must not be declared"
        );
    }
    let schema = &doc["components"]["schemas"]["NoticeGrant"];
    let props = schema["properties"]
        .as_object()
        .expect("NoticeGrant properties");
    let mut have: Vec<&str> = props.keys().map(String::as_str).collect();
    have.sort_unstable();
    let mut want = KEYS.to_vec();
    want.sort_unstable();
    assert_eq!(have, want, "the five keys of NoticeGrant");
}

#[test]
fn the_texts_equal_the_source_constants() {
    let src = read_raw(ROUTES_SRC);
    let forbidden = literal_following(&src, "\"approvals_key_required\",");
    assert_eq!(
        forbidden,
        "this API key cannot use the notice grants API; create one with \"approvals\": true"
    );
    let invalid = literal_following(&src, "\"invalid_capability\",");
    assert_eq!(invalid, "`capability` is not a capability name");
    let admin = normalise(&read_raw(ADMIN));
    assert_mentions(ADMIN, &admin, &[&format!("message \"{invalid}\"")]);
    assert_mentions(ADMIN, &admin, &["(the message names this API)"]);
}

#[test]
fn guide_install_and_the_notices_spec_say_the_page_and_api_exist() {
    let guide = read_norm(GUIDE);
    assert_mentions(
        GUIDE,
        &guide,
        &[
            "The user can also list and turn off their notices in the Notices tab of the approval UI (the admin API's `GET` and `DELETE /v1/notice-grants`); granting is chat only, and a revoke from either place gives you the same empty `404`.",
            "(turning notices off, in chat or in the Notices tab of the approval UI, gives the same empty `404`, and only the chat command turns them on)",
        ],
    );
    let install = read_norm(INSTALL);
    assert_mentions(
        INSTALL,
        &install,
        &[
            "The list and the turn off are also available without chat: `GET /v1/notice-grants`, `DELETE /v1/notice-grants/:capability` and `DELETE /v1/notice-grants` on the admin listener (a session or an `approvals` API key, the caller's own grants only; `docs/ADMIN-API.md`, \"User notice grants\") and the Notices tab of the approval UI. The API cannot grant",
            "`via` `self` from the chat command and `api` from the routes",
            "a revoke from the Notices tab or the `DELETE` routes, stops sends at once",
        ],
    );
    let spec = read_norm(NOTICES_SPEC);
    assert_mentions(
        NOTICES_SPEC,
        &spec,
        &[
            "now built, see `docs/specs/2026-12-28-v2-notice-grants-page.md`",
            "Granting stays chat only.",
            // Section 8 is the record of the original change and keeps its text.
            "No admin route and no `/v1/notices` in OpenAPI or ADMIN-API",
        ],
    );
    assert_absent(
        NOTICES_SPEC,
        &spec,
        &["the admin routes, the OpenAPI document and the UI repository are untouched"],
    );
    assert!(
        std::path::Path::new(&repo_root().join(GRANTS_SPEC)).exists(),
        "the notice grants spec exists"
    );
}

#[test]
fn project_state_has_the_row_and_the_bullet_and_no_new_risk() {
    let raw = read_raw(STATE);
    assert_table_row(STATE, &raw, ROW_TITLE);
    let row = raw
        .lines()
        .find(|l| l.starts_with(ROW_TITLE))
        .expect("status row");
    for needle in [
        "docs/specs/2026-12-28-v2-notice-grants-page.md",
        "`GET /v1/notice-grants`, `DELETE /v1/notice-grants/:capability` and `DELETE /v1/notice-grants`",
        "a session or an `approvals` API key",
        "`403 approvals_key_required`",
        "the Notices tab of the approval UI",
        "`204` whether or not a row existed",
        "`400 invalid_capability`",
        "`via` `api` (chat keeps `self`)",
        "Granting stays chat only",
        "No migration, environment variable, metric, RBAC rule, network rule, chart value or risk.",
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
        "docs/specs/2026-12-28-v2-notice-grants-page.md",
        "no migration; no new environment variable",
        "three admin routes",
        "no new metric, RBAC rule, network rule, chart value or API key scope",
        "no new accepted risk (the highest stays 608)",
    ] {
        assert!(
            normalise(bullet).contains(&normalise(needle)),
            "the bullet lacks {needle:?}"
        );
    }
    assert!(
        normalise(&raw).contains("no admin route in that change"),
        "the notices bullet no longer says there is no admin route at all"
    );
    assert!(
        risk_exists(&raw, 608),
        "the last risk before this change stays"
    );
    assert!(highest_risk(&raw) >= 608, "no accepted risk is removed");
}

#[test]
fn the_changelog_doc_tests_and_gate_list_the_work() {
    let log = read_raw("CHANGELOG.md");
    let added = normalise(between(
        changelog_unreleased(&log),
        "\n### Added\n",
        "\n### ",
    ));
    assert_mentions(
        "Added",
        &added,
        &[
            "- `GET /v1/notice-grants`, `DELETE /v1/notice-grants/:capability` and `DELETE /v1/notice-grants` let a user list and turn off their own capability notices (a session or an `approvals` key).",
        ],
    );
    assert_mentions(
        "docs/DOC-TESTS.md",
        &read_norm("docs/DOC-TESTS.md"),
        &["`docs_notice_grants.rs`", "`User notice grants` section"],
    );
    assert!(
        read_raw("e2e/gate/no-cluster.txt")
            .lines()
            .any(|l| l.trim() == "docs_notice_grants"),
        "docs_notice_grants is a no-cluster file"
    );
    assert!(
        read_raw("e2e/gate/baseline-durations.txt")
            .lines()
            .any(|l| l.split_whitespace().nth(1) == Some("docs_notice_grants")),
        "the baseline durations list docs_notice_grants"
    );
    let map = read_raw("e2e/gate/affected.map");
    for prefix in [
        "crates/store/src/notice_grant.rs",
        "crates/coordinator/src/admin/notice_grant_routes.rs",
    ] {
        assert!(
            map.lines().any(|l| {
                let mut t = l.split_whitespace();
                t.next() == Some(prefix) && t.any(|s| s == "capability_notices")
            }),
            "the rule of {prefix} selects capability_notices"
        );
    }
}

#[test]
fn the_new_text_avoids_the_words_identifiers_and_paths_public_docs_avoid() {
    let admin = read_raw(ADMIN);
    let state = read_raw(STATE);
    let log = read_raw("CHANGELOG.md");
    let guide = read_raw(GUIDE);
    let install = read_raw(INSTALL);
    let texts: Vec<(&str, String)> = vec![
        ("admin section", admin_section(&admin).to_string()),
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
            "changelog",
            log.lines()
                .find(|l| l.starts_with("- `GET /v1/notice-grants`"))
                .expect("changelog entry")
                .to_string(),
        ),
        (
            "guide sentence",
            between(
                &guide,
                "The user can also list and turn off",
                "A capability named",
            )
            .to_string(),
        ),
        (
            "install sentence",
            between(
                &install,
                "The list and the turn off are also available",
                "A message over",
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
            assert!(
                !is_requirement_id(token),
                "{name} must not contain the identifier {token:?}"
            );
        }
    }
}

fn is_requirement_id(token: &str) -> bool {
    token
        .strip_prefix("NG")
        .is_some_and(|d| !d.is_empty() && d.len() <= 2 && d.bytes().all(|b| b.is_ascii_digit()))
}

fn scan(dir: &std::path::Path, skip: &[std::path::PathBuf], out: &mut Vec<String>) {
    for entry in std::fs::read_dir(dir).expect("read_dir").flatten() {
        let path = entry.path();
        let name = entry.file_name();
        if name == "target" || name == "node_modules" || name == ".git" {
            continue;
        }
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
                if let Some(id) = text
                    .split(|c: char| !c.is_ascii_alphanumeric())
                    .find(|t| is_requirement_id(t))
                {
                    out.push(format!("{}: {id}", path.display()));
                }
            }
        }
    }
}

#[test]
fn requirement_ids_appear_only_in_the_spec_and_this_file() {
    let root = repo_root();
    let mut skip = vec![
        root.join("docs/specs"),
        root.join("e2e/tests/docs_notice_grants.rs"),
    ];
    skip.push(root.join("e2e/target"));
    let mut found = Vec::new();
    for dir in ["docs", "crates", "reference", "e2e/tests"] {
        scan(&root.join(dir), &skip, &mut found);
    }
    if let Some(id) = read_raw("CHANGELOG.md")
        .split(|c: char| !c.is_ascii_alphanumeric())
        .find(|t| is_requirement_id(t))
    {
        found.push(format!("CHANGELOG.md: {id}"));
    }
    assert!(
        found.is_empty(),
        "requirement ids outside the spec and this file: {found:?}"
    );
    assert!(is_requirement_id("NG4") && !is_requirement_id("NGINX") && !is_requirement_id("NG"));
}

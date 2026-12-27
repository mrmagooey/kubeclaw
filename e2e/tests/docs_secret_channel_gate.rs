//! Docs gate for the `/secret` channel gate (docs/specs/2026-12-27-v2-secret-channel-gate.md, SG1 to SG16, mainly SG2, SG7, SG8,
//! SG11, SG12 and SG14): INSTALL's sentence in sections 11, 11a and "Letting users add their own services", the 11a bullet with
//! its two command blocks, the upgrade note, the adapter guide's section 14, the refusal text and the audit reason compared with
//! the source, PROJECT-STATE (status row, "Current numbers", risks 249 and 592), the changelog, the doc test list, and the words
//! the public docs avoid. No cluster: string presence in the shipped docs, whitespace-normalised.
mod support_docs;
use support_docs::{
    assert_changelog_mentions, assert_mentions, assert_table_row, highest_risk, normalise,
    read_norm, read_raw,
};

const GUIDE: &str = "docs/channel-adapter-guide.md";
const INSTALL: &str = "docs/INSTALL.md";
const STATE: &str = "docs/PROJECT-STATE.md";
const SOURCE: &str = "crates/coordinator/src/secrets/chat.rs";

const SENTENCE: &str = "`/secret` is accepted from a `none` or `adapter_attested` channel only when both the instance's role and the cap role grant `invoke secret:user`. Without it the message is refused with a fixed text.";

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

fn risk_line(raw: &str, n: u32) -> String {
    let prefix = format!("{n}. **");
    raw.lines()
        .find(|l| l.starts_with(&prefix))
        .unwrap_or_else(|| panic!("no risk {n}"))
        .to_string()
}

fn install_section_11(raw: &str) -> &str {
    between(raw, "## 11. Widen `unverified-ceiling`", "\n## 11a.")
}

fn install_section_11a(raw: &str) -> &str {
    between(raw, "## 11a. Device-bound channels", "\n## 12.")
}

fn install_users(raw: &str) -> &str {
    between(raw, "How a user adds a key:", "\n### ")
}

fn keep_bullet(raw: &str) -> &str {
    between(
        raw,
        "- **Keeping `/secret` on this channel.**",
        "\n- **Letting users link devices",
    )
}

/// The refusal text and the audit reason as the coordinator source spells them.
fn source_texts() -> (String, String) {
    let src = read_raw(SOURCE);
    let at = src
        .find("pub(crate) const CHANNEL_REFUSAL")
        .expect("CHANNEL_REFUSAL");
    let rest = &src[at..];
    let open = rest.find('"').expect("refusal text start") + 1;
    let close = rest[open..].find('"').expect("refusal text end");
    let refusal = rest[open..open + close].to_string();
    let at = src
        .find("reason=channel_not_verified")
        .expect("the channel_not_verified audit reason");
    let start = src[..at].rfind('"').expect("reason start") + 1;
    let end = at + src[at..].find('"').expect("reason end");
    let reason = src[start..end].to_string();
    (refusal, reason)
}

fn new_text() -> Vec<(&'static str, String)> {
    let install = read_raw(INSTALL);
    let guide = read_raw(GUIDE);
    let state = read_raw(STATE);
    let log = read_raw("CHANGELOG.md");
    let mut risks = String::new();
    for n in [249, 592] {
        risks.push_str(&risk_line(&state, n));
        risks.push('\n');
    }
    let from = log
        .find("- Operator change (behaviour): `/secret` is off by default")
        .expect("changelog changed entry");
    let sec = log
        .find("- `/secret` is honoured from a `none`")
        .expect("changelog security entry");
    vec![
        (
            "install 11",
            between(
                install_section_11(&install),
                "`/secret` is accepted from",
                "\n\n### ",
            )
            .to_string(),
        ),
        ("install 11a bullet", keep_bullet(&install).to_string()),
        ("install users", install_users(&install).to_string()),
        (
            "install upgrade note",
            between(&install, "7a. **`/secret` on", "\n8. ").to_string(),
        ),
        (
            "guide 14",
            between(
                &guide,
                "**A weak scheme needs the operator's grant.**",
                "\n1. ",
            )
            .to_string(),
        ),
        ("risks", risks),
        (
            "changelog",
            format!(
                "{}\n{}",
                log[from..].lines().next().unwrap(),
                log[sec..].lines().next().unwrap()
            ),
        ),
    ]
}

#[test]
fn install_carries_the_sentence_in_three_places() {
    let raw = read_raw(INSTALL);
    let want = normalise(SENTENCE);
    for (name, part) in [
        ("section 11", install_section_11(&raw)),
        ("section 11a", install_section_11a(&raw)),
        ("letting users add their own services", install_users(&raw)),
    ] {
        assert!(
            normalise(part).contains(&want),
            "INSTALL {name} lacks the sentence"
        );
    }
}

#[test]
fn the_keep_bullet_states_the_grants_and_the_commands() {
    let raw = read_raw(INSTALL);
    let bullet = normalise(keep_bullet(&raw));
    assert_mentions(
        "keep bullet",
        &bullet,
        &[
            "It is off by default",
            "an adapter on these schemes asserts who is writing",
            "BOTH roles",
            "`secret:user`",
            "`secret:*` works the same",
            "`attested-ceiling`",
            "`unverified-ceiling`",
            "`ceiling_role`",
            "A user needs no grant of their own",
            "Keys already stored keep working",
            "`kubeclaw-admin secret`",
            "an admin superuser or hold `invoke secret:user` themselves",
            "kubeclaw-admin role get attested-ceiling",
            "kubeclaw-admin role put attested-ceiling --file /tmp/attested-ceiling.json",
            "echo '{\"permissions\": [{\"verb\": \"invoke\", \"resource\": \"secret:user\"}]}' > /tmp/signal-secret.json",
            "kubeclaw-admin role put signal-secret --file /tmp/signal-secret.json",
            "kubeclaw-admin binding create --role signal-secret --subject-kind channel_instance --subject signal-main",
            "risk 592",
            "refused;reason=channel_not_verified",
            "`kubeclaw/service_add` and `kubeclaw/service_remove` tools on that instance",
        ],
    );
    let install = read_norm(INSTALL);
    assert_mentions(
        "group_policy bullet",
        &install,
        &["`/secret` stay DM-only and need the ceiling grant on this scheme"],
    );
}

#[test]
fn the_upgrade_note_is_in_the_upgrading_list() {
    let raw = read_raw(INSTALL);
    let note = normalise(between(&raw, "7a. **`/secret` on", "\n8. "));
    assert_mentions(
        "upgrade note",
        &note,
        &[
            "`none` and `adapter_attested` channels",
            "stops working on Signal-like attested channels",
            "`invoke secret:user` to both the instance's role and the cap role",
            "Keys already stored keep working",
            "`kubeclaw/service_add` and `kubeclaw/service_remove` tools follow the same rule",
        ],
    );
}

#[test]
fn the_guide_section_14_names_the_schemes_the_grant_and_the_refusal() {
    let (refusal, _) = source_texts();
    let raw = read_raw(GUIDE);
    let part = normalise(between(
        &raw,
        "**A weak scheme needs the operator's grant.**",
        "\n1. ",
    ));
    assert_mentions(
        "guide 14",
        &part,
        &[
            "`verification` `none` or `adapter_attested`",
            "`invoke secret:user`",
            "`secret_refused`",
            &refusal,
            "a bare `/secret` and a preview included",
            "`oidc_jwt`, `matrix_event`, `signed_webhook`",
        ],
    );
    assert_mentions(
        "guide pointer",
        &normalise(&raw),
        &["A `none` or `adapter_attested` channel also needs the operator's grant for the command to work at all."],
    );
}

#[test]
fn the_texts_in_the_docs_are_the_ones_the_source_has() {
    let (refusal, reason) = source_texts();
    assert_eq!(
        refusal,
        "Keys cannot be set from this channel. Use a verified channel or ask your operator."
    );
    assert_eq!(reason, "refused;reason=channel_not_verified");
    for doc in [INSTALL, STATE, "CHANGELOG.md", GUIDE] {
        let norm = read_norm(doc);
        assert!(norm.contains(&refusal), "{doc} lacks the refusal text");
    }
    for doc in [INSTALL, STATE, "CHANGELOG.md"] {
        assert!(
            read_norm(doc).contains(&reason),
            "{doc} lacks the audit reason"
        );
    }
}

#[test]
fn project_state_has_the_row_the_bullet_and_risks_249_and_592() {
    let raw = read_raw(STATE);
    let r249 = risk_line(&raw, 249);
    assert!(r249.contains("risk 592"), "risk 249 names risk 592: {r249}");
    assert!(
        normalise(&r249).contains("invoke secret:user"),
        "risk 249 names the grant"
    );
    let r592 = risk_line(&raw, 592);
    for needle in [
        "(secret channel gate)",
        "`secret:user`",
        "`none` or `adapter_attested`",
        "The default is off",
        "risk 424",
        "`secret:*` in both roles",
        "`kubeclaw/service_add` and `kubeclaw/service_remove`",
        "remove a linked user's services and stored keys",
    ] {
        assert!(
            normalise(&r592).contains(&normalise(needle)),
            "risk 592 lacks {needle:?}: {r592}"
        );
    }
    assert!(
        highest_risk(&raw) >= 592,
        "the highest accepted risk is at least 592"
    );
    assert_table_row(
        STATE,
        &raw,
        "| **Secret command gated by the channel ceiling (secret channel gate)** |",
    );
    let state = read_norm(STATE);
    assert_mentions(
        STATE,
        &state,
        &[
            "docs/specs/2026-12-27-v2-secret-channel-gate.md",
            "no migration; no new environment variable; no RBAC rule, network rule or chart value; one new fixed refusal text and one new audit reason",
            "highest accepted risk 592 (next is 593)",
            "a bare `/secret` is refused too",
            "A failed ceiling read answers the existing try-again text and stores nothing",
        ],
    );
}

#[test]
fn the_changelog_doc_tests_and_gate_list_the_work() {
    assert_changelog_mentions(&[
        "channel_not_verified",
        "invoke secret:user",
        "Operator change (behaviour): `/secret` is off by default on `none` and `adapter_attested` channels (Signal, IRC)",
        "to the channel instance's role and to the cap role",
        "Keys already stored keep working",
        "before, an adapter on those schemes could replace a linked user's stored key for a service",
    ]);
    let log = read_raw("CHANGELOG.md");
    let changed = between(&log, "\n### Changed\n", "\n### Fixed\n");
    assert!(
        changed.contains("`/secret` is off by default"),
        "the behaviour entry is under Changed"
    );
    let security = between(&log, "\n### Security\n", "\n## [0.1.0]");
    assert!(
        security.contains("`/secret` is honoured from a `none` or `adapter_attested` channel"),
        "the security entry is under Security"
    );
    let doc_tests = read_norm("docs/DOC-TESTS.md");
    assert_mentions(
        "docs/DOC-TESTS.md",
        &doc_tests,
        &["`docs_secret_channel_gate.rs`", "risk 592"],
    );
    let gate = read_raw("e2e/gate/no-cluster.txt");
    assert!(
        gate.lines().any(|l| l.trim() == "docs_secret_channel_gate"),
        "docs_secret_channel_gate is a no-cluster file"
    );
}

#[test]
fn the_new_text_avoids_the_words_identifiers_and_paths_public_docs_avoid() {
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
    let paths = [joined(&["/ho", "me/"]), joined(&[".super", "powers"])];
    let branch = joined(&["fix/", "secret"]);
    for (name, text) in new_text() {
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
        assert!(!text.contains(&branch), "{name} names a branch");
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
            // A letter-digit identifier of a review, finding or task (one capital letter and one or two digits).
            assert!(
                !((b.len() == 2 || b.len() == 3)
                    && b[0].is_ascii_uppercase()
                    && b[1..].iter().all(char::is_ascii_digit)),
                "{name} must not contain the identifier {token:?}"
            );
            // A commit id: seven or more hex digits that include a digit and a letter.
            assert!(
                !(token.len() >= 7
                    && token
                        .chars()
                        .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
                    && token.chars().any(|c| c.is_ascii_digit())
                    && token.chars().any(|c| c.is_ascii_alphabetic())),
                "{name} must not contain a commit id: {token:?}"
            );
            // The requirement ids of the spec stay in the spec and this file.
            let digits = token.strip_prefix("SG");
            assert!(
                !digits.is_some_and(|d| !d.is_empty() && d.bytes().all(|x| x.is_ascii_digit())),
                "{name} carries the requirement id {token:?}"
            );
        }
    }
}

#[test]
fn no_shipped_doc_carries_a_requirement_id() {
    for doc in [GUIDE, INSTALL, STATE, "CHANGELOG.md", "docs/DOC-TESTS.md"] {
        let raw = read_raw(doc);
        for t in raw.split(|c: char| !c.is_ascii_alphanumeric()) {
            let digits = t.strip_prefix("SG");
            assert!(
                !digits.is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit())),
                "{doc} carries the requirement id {t:?}"
            );
        }
    }
}

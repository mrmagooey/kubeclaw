//! docs/INSTALL.md checks added with the phase-2 docs pass (docs/plans/2026-11-30-v2-docs-phase2.md, B2). No database, no cluster.
//!
//! * every link of the table of contents and quick start resolves to a heading (GitHub's anchor rule);
//! * the documented `anthropic` catalog entry is a valid catalog entry (the broker's own parser) with a named-header credential;
//! * every Service-CIDR literal in `deploy/base` and `deploy/components` is a row of step 3 with the right file and line;
//! * the PostgreSQL minimum is `15` wherever INSTALL states one (quick start included), and the bundled image is newer than that.
use std::collections::BTreeSet;
use std::path::PathBuf;

const INSTALL: &str = include_str!("../../../docs/INSTALL.md");

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// GitHub's heading anchor: lowercase, drop everything but letters, digits, `-`, `_` and spaces, spaces become `-`.
fn slug(heading: &str) -> String {
    heading
        .trim()
        .to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_' || *c == ' ')
        .map(|c| if c == ' ' { '-' } else { c })
        .collect()
}

fn headings() -> BTreeSet<String> {
    let mut in_fence = false;
    let mut out = BTreeSet::new();
    for line in INSTALL.lines() {
        if line.starts_with("```") {
            in_fence = !in_fence;
        }
        if !in_fence && line.starts_with('#') {
            out.insert(slug(line.trim_start_matches('#')));
        }
    }
    out
}

#[test]
fn the_contents_and_quick_start_links_resolve_to_headings() {
    let start = INSTALL.find("## Contents").expect("a Contents section");
    let end = INSTALL.find("## 0. Tooling").expect("section 0");
    let block = &INSTALL[start..end];
    let heads = headings();
    let re = regex::Regex::new(r"\]\(#([^)]+)\)").unwrap();
    let mut n = 0;
    for c in re.captures_iter(block) {
        n += 1;
        assert!(heads.contains(&c[1]), "no heading for the link #{}", &c[1]);
    }
    assert!(n >= 30, "the table of contents shrank: {n} links");
}

#[test]
fn the_documented_anthropic_entry_parses_as_a_catalog_entry() {
    let head = INSTALL
        .find("### The `anthropic` catalog entry")
        .expect("the anthropic section");
    let rest = &INSTALL[head..];
    let open = rest.find("```json\n").expect("a json block") + "```json\n".len();
    let close = open + rest[open..].find("```").unwrap();
    let entry: serde_json::Value =
        serde_json::from_str(&rest[open..close]).expect("the block is one JSON object");
    let catalog =
        kubeclaw_broker::Catalog::from_json(&serde_json::json!({ "entries": [entry.clone()] }))
            .expect("a valid catalog");
    let e = &catalog.entries[0];
    assert_eq!(
        e.id, "anthropic",
        "the coordinator names the credential `anthropic`"
    );
    assert_eq!(
        e.position,
        kubeclaw_broker::CredentialPosition::NamedHeader {
            name: "x-api-key".into()
        }
    );
    // The prose names this credential: `broker-credentials`, key `anthropic-api-key` (section 5's Secret and the patch command).
    assert!(e.credential_ref.is_some());
    assert_eq!(entry["credential_ref"]["name"], "broker-credentials");
    assert_eq!(entry["credential_ref"]["key"], "anthropic-api-key");
    for needle in [
        "`anthropic-api-key` key of `broker-credentials`",
        "`credential_ref.name` must be `broker-credentials`",
        r#""stringData": {"anthropic-api-key""#,
    ] {
        assert!(INSTALL.contains(needle), "the prose lost: {needle}");
    }
}

/// Every non-comment yaml line under `dir` holding a Service/pod-CIDR literal, as `(path relative to the repo, 1-based line)`.
fn cidr_literal_lines(dir: &std::path::Path, out: &mut BTreeSet<(String, usize)>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            cidr_literal_lines(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("yaml") {
            let text = std::fs::read_to_string(&path).unwrap();
            for (i, l) in text.lines().enumerate() {
                if !l.trim_start().starts_with('#')
                    && (l.contains("10.96.") || l.contains("10.244."))
                {
                    let rel = path
                        .strip_prefix(repo().canonicalize().unwrap())
                        .unwrap()
                        .to_str()
                        .unwrap()
                        .to_string();
                    out.insert((rel, i + 1));
                }
            }
        }
    }
}

#[test]
fn every_service_cidr_literal_in_deploy_is_a_correct_row_of_step_3() {
    let a = INSTALL
        .find("## 3. If your cluster's Service CIDR")
        .unwrap();
    let b = INSTALL.find("## 4. Namespace").unwrap();
    let step3 = &INSTALL[a..b];
    let root = repo().canonicalize().unwrap();
    let mut found = BTreeSet::new();
    cidr_literal_lines(&root.join("deploy/base"), &mut found);
    cidr_literal_lines(&root.join("deploy/components"), &mut found);
    cidr_literal_lines(&root.join("deploy/overlays"), &mut found);

    // Table rows end `| `file` (... line N) |`.
    let re = regex::Regex::new(r"(?m)^\|.*`(deploy/[\w./-]+\.yaml)` \([^)]*line (\d+)\)").unwrap();
    let rows: Vec<(String, usize)> = re
        .captures_iter(step3)
        .map(|c| (c[1].to_string(), c[2].parse().unwrap()))
        .collect();
    assert_eq!(
        rows.len(),
        found.len(),
        "step 3 has {} rows but deploy/ holds {} CIDR literal lines: {found:?}",
        rows.len(),
        found.len()
    );
    let table: BTreeSet<(String, usize)> = rows.into_iter().collect();
    assert_eq!(
        table, found,
        "a row names a wrong file:line (or a literal has no row); the table is the left set"
    );
    assert!(
        step3.contains("**fifteen places**"),
        "the prose count must match the table"
    );
}

#[test]
fn the_postgres_minimum_is_15_everywhere_and_the_bundled_image_meets_it() {
    let re = regex::Regex::new(r"(?i)postgres(?:ql)?\s+\*{0,2}(\d+)\*{0,2}\s+or\s+(?:newer|later)")
        .unwrap();
    let mut n = 0;
    for c in re.captures_iter(INSTALL) {
        n += 1;
        assert_eq!(&c[1], "15", "{}", &c[0]);
    }
    assert!(
        n >= 3,
        "the minimum is stated in section 0, External PostgreSQL and the sizing section"
    );
    // The quick start words it as "your own 15 or newer", which the regex above does not see.
    let qs_start = INSTALL.find("## Quick start").unwrap();
    let qs = &INSTALL[qs_start..INSTALL.find("## 0. Tooling").unwrap()];
    let qs_re =
        regex::Regex::new(r"(?i)\bown\s+\*{0,2}(\d+)\*{0,2}\s+or\s+(?:newer|later)").unwrap();
    let c = qs_re
        .captures(qs)
        .expect("the quick start states the Postgres minimum");
    assert_eq!(&c[1], "15", "quick start: {}", &c[0]);
    let image = std::fs::read_to_string(repo().join("deploy/base/postgres.yaml")).unwrap();
    let major: u32 = image
        .split("image: postgres:")
        .nth(1)
        .unwrap()
        .split(|c: char| !c.is_ascii_digit())
        .next()
        .unwrap()
        .parse()
        .unwrap();
    assert!(major >= 15);
    assert!(INSTALL.contains(&format!("bundled Postgres image is PostgreSQL {major}")));
}

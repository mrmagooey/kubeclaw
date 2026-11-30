//! docs/INSTALL.md checks added with the phase-2 docs pass (docs/plans/2026-11-30-v2-docs-phase2.md, B2). No database, no cluster.
//!
//! * every link of the table of contents and quick start resolves to a heading (GitHub's anchor rule);
//! * the documented `anthropic` catalog entry is a valid catalog entry (the broker's own parser) with a named-header credential;
//! * every Service-CIDR literal in `deploy/base` is named, by file, in step 3;
//! * the PostgreSQL minimum is `15` wherever INSTALL states one, and the bundled image is newer than that.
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
    let catalog = kubeclaw_broker::Catalog::from_json(&serde_json::json!({ "entries": [entry] }))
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
    assert!(e.credential_ref.is_some());
}

#[test]
fn every_service_cidr_literal_in_deploy_base_is_named_in_step_3() {
    let a = INSTALL
        .find("## 3. If your cluster's Service CIDR")
        .unwrap();
    let b = INSTALL.find("## 4. Namespace").unwrap();
    let step3 = &INSTALL[a..b];
    let mut files = 0;
    for entry in std::fs::read_dir(repo().join("deploy/base")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("yaml") {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let literal = text.lines().any(|l| {
            !l.trim_start().starts_with('#') && (l.contains("10.96.") || l.contains("10.244."))
        });
        if literal {
            files += 1;
            let rel = format!(
                "deploy/base/{}",
                path.file_name().unwrap().to_str().unwrap()
            );
            assert!(
                step3.contains(&rel),
                "{rel} holds a Service-CIDR literal that step 3 does not name"
            );
        }
    }
    assert_eq!(
        files, 4,
        "restricted-dns, broker-dns, broker and coordinator"
    );
    // The three 10.96.0.1/32 API-server rules and the component's copy.
    assert!(step3.contains("deploy/components/secret-backend-kubernetes/networkpolicy.yaml"));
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
        "the minimum is stated in the quick start, section 0 and External PostgreSQL"
    );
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

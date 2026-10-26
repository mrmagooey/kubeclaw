//! Fixture and docs gate for public egress (docs/specs/2026-10-24-v2-public-egress.md). No cluster: string and schema checks
//! over the shipped files, whitespace-normalised, plus the stale phrases that must be gone. The fixture pins live here, not
//! in `public_egress.rs`, so that file stays 100% cluster tests that all call `ensure_control_plane()`.
use std::path::PathBuf;

use kubeclaw_broker::{Catalog, Destination};

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent().expect("e2e crate has a parent").to_path_buf()
}

fn read_raw(rel: &str) -> String {
    std::fs::read_to_string(root().join(rel)).unwrap_or_else(|e| panic!("reading {rel}: {e}"))
}

fn read_norm(rel: &str) -> String {
    read_raw(rel).split_whitespace().collect::<Vec<_>>().join(" ")
}

fn assert_mentions(name: &str, doc: &str, needles: &[&str]) {
    let missing: Vec<&&str> = needles.iter().filter(|n| !doc.contains(**n)).collect();
    assert!(missing.is_empty(), "{name} does not mention: {missing:?}");
}

/// The e2e overlay's `catalog.json` block, parsed as JSON (no kustomize, no kubectl).
fn e2e_catalog_json() -> serde_json::Value {
    let raw = read_raw("e2e/manifests/broker-catalog-patch.yaml");
    let start = raw.find("catalog.json: |").expect("broker-catalog ConfigMap present") + "catalog.json: |".len();
    let tail = &raw[start..];
    let end = tail.find("\n---").or_else(|| tail.find("\nkind:")).unwrap_or(tail.len());
    serde_json::from_str(&tail[..end]).expect("catalog.json block must be valid JSON")
}

#[test]
fn the_e2e_catalog_carries_the_public_and_tcp_entries_and_the_broker_would_boot_with_it() {
    let catalog = Catalog::from_json(&e2e_catalog_json()).expect("the real broker schema accepts the e2e catalog");
    let find = |id: &str| catalog.entries.iter().find(|e| e.id == id).unwrap_or_else(|| panic!("{id} missing"));

    let Destination::Public { public: probe } = &find("public-probe").destination else { panic!("public-probe is not a public entry") };
    assert_eq!(probe.hosts, vec!["api.acme.test".to_string(), "*.pub.acme.test".to_string()]);
    assert!(!probe.any_public);
    assert_eq!(probe.ports, vec![8443]);
    assert_eq!(probe.allow_private_cidrs.iter().map(|c| c.to_string()).collect::<Vec<_>>(), vec!["192.168.58.13/32"]);

    let Destination::Public { public: open } = &find("public-open").destination else { panic!("public-open is not a public entry") };
    assert!(open.any_public && open.hosts.is_empty());
    assert_eq!(open.ports, vec![8443]);
    assert_eq!(open.allow_private_cidrs, probe.allow_private_cidrs);

    let Destination::Tcp { tcp: literal } = &find("tcp-literal").destination else { panic!("tcp-literal is not a tcp entry") };
    assert!(literal.hosts.is_empty());
    assert_eq!(literal.cidrs.iter().map(|c| c.to_string()).collect::<Vec<_>>(), vec!["192.168.58.10/32"]);
    assert_eq!(literal.ports, vec![18080]);

    let Destination::Tcp { tcp: named } = &find("tcp-name").destination else { panic!("tcp-name is not a tcp entry") };
    assert_eq!(named.hosts, vec!["x.tcp.acme.test".to_string()]);
    assert_eq!(named.cidrs.iter().map(|c| c.to_string()).collect::<Vec<_>>(), vec!["192.168.58.13/32"]);
    assert_eq!(named.ports, vec![8443]);

    assert!(
        find("public-probe").auth_required()
            && find("public-open").auth_required()
            && find("tcp-literal").auth_required()
            && find("tcp-name").auth_required(),
        "never an open route"
    );
    // The broker's startup gate over the whole overlay catalog (it also holds a Range entry): the declared ranges of
    // e2e/manifests/broker.yaml accept it, no ranges refuse it.
    let ranges: Vec<ipnet::Ipv4Net> = vec!["10.244.0.0/16".parse().unwrap(), "10.96.0.0/12".parse().unwrap()];
    catalog.validate_ranges(&ranges, None).expect("the overlay catalog must load with the e2e internal ranges");
    assert!(catalog.validate_ranges(&[], None).is_err());
}

#[test]
fn the_fixture_leaf_names_and_the_fake_dns_zone_agree() {
    let script = read_raw("e2e/secret-backends-up.sh");
    assert!(
        script.contains(r#"LEAF_SANS="DNS:api.acme.test,DNS:other.acme.test,DNS:pub.acme.test,DNS:x.pub.acme.test,DNS:x.tcp.acme.test""#),
        "the leaf must cover the public fixture names"
    );
    assert!(!script.contains("DNS:bad.pub.acme.test"), "bad.pub.acme.test must stay OUT of the SANs: it is the name-mismatch case");
    for needed in ["issue_leaf()", "leaf_covers_public_names()"] {
        assert!(script.contains(needed), "secret-backends-up.sh lost {needed:?}");
    }
    let dns = read_norm("e2e/manifests/fake-public-dns.yaml");
    assert_mentions(
        "fake-public-dns.yaml",
        &dns,
        &[
            "192.168.58.13 api.acme.test other.acme.test",
            "192.168.58.13 pub.acme.test x.pub.acme.test bad.pub.acme.test",
            "192.168.58.14 private.acme.test",
            "10.96.0.60 cluster.acme.test",
        ],
    );
    // The existing egress clause (TCP 8443 to 192.168.58.13/32) is reused, no duplicate is added.
    assert_eq!(read_raw("e2e/manifests/broker-egress-patch.yaml").matches("192.168.58.13/32").count(), 1);
}

/// The text of `doc` from the first `start` up to (not including) the first `end` after it. Whitespace-normalised input.
fn section<'a>(doc: &'a str, start: &str, end: &str) -> &'a str {
    let from = doc.find(start).unwrap_or_else(|| panic!("no {start:?}"));
    let rest = &doc[from..];
    let to = rest[start.len()..].find(end).map(|i| i + start.len()).unwrap_or(rest.len());
    &rest[..to]
}

#[test]
fn install_documents_the_public_entry_the_networkpolicy_and_the_warning() {
    let doc = read_norm("docs/INSTALL.md");
    assert_mentions(
        "INSTALL.md",
        &doc,
        &[
            "### A `public` entry (open https egress)",
            r#""public": {"hosts": ["*.example.org""#,
            r#""any_public": true"#,
            "`ports` defaults to `[443]`",
            "A `public` entry requires `KUBECLAW_INTERNAL_RANGES`",
            "catalog contains a Range, public or tcp entry but KUBECLAW_INTERNAL_RANGES is unset or empty",
            "`allow_private_cidrs` (default none) opens a sub-block of private or shared space for THIS entry only",
            "the entry does not inherit the dynamic boundary policy's `allow_private_cidrs`",
            "plus the extra roots in `KUBECLAW_DYNAMIC_CA_BUNDLE`",
            "pass through unchanged, including `Cookie` and `X-Forwarded-*`",
            "accepted public entry '<id>'",
            "WARN public entry '<id>' has any_public=true",
            "kind=public",
            "an exfiltration channel",
            "can send any data it holds",
            "prefer hosts over `any_public`",
            "The grant `credential:<id>` is the only gate on who may use the entry",
            "name: broker-egress-public",
            "cidr: 0.0.0.0/0",
            // The exact deny-list ranges, contiguous and in order: a bare "0.0.0.0/8" would also match "10.0.0.0/8".
            "except: - 0.0.0.0/8 - 10.0.0.0/8 - 100.64.0.0/10 - 127.0.0.0/8 - 169.254.0.0/16 - 172.16.0.0/12 - 192.0.0.0/24 - 192.168.0.0/16 - 198.18.0.0/15 - 224.0.0.0/4 - 240.0.0.0/4 - <pod-cidr>",
            "- <service-cidr> ports: - protocol: TCP port: 443",
            "a fourth place to keep in step",
            "`broker-egress-public` applied",
        ],
    );
    assert!(
        !doc.contains("deploy/reference/broker-egress-public.yaml"),
        "no reference file is shipped for the public NetworkPolicy; the snippet lives in INSTALL.md"
    );
    assert!(!doc.contains("are still `Host` or `Range` entries"), "INSTALL.md still lists only Host and Range as usable credentials");
    assert!(doc.contains("are still `Host`, `Range` or `public` entries"));
}

#[test]
fn the_guides_document_the_addressing_the_facts_and_the_pass_through_headers() {
    let capability = read_norm("docs/capability-author-guide.md");
    assert_mentions(
        "capability-author-guide.md",
        &capability,
        &[
            "plain `Host`, `Range` or `public` entry",
            "**A `public` entry: an https host the model chooses.**",
            "`<broker>/<id>/<dns-name>[:port]/<rest>`",
            "always dials https",
            "never follows a redirect",
            "IPv4 addresses only",
            "`403 destination not allowed`",
            "`502 upstream request failed`",
            "`Cookie` and `X-Forwarded-*` included",
            "can be steered by prompt injection",
        ],
    );
    assert!(
        !capability.contains("must exist and be a plain `Host` or `Range` entry"),
        "capability-author-guide.md still lists only Host and Range"
    );
    let tool = read_norm("docs/tool-author-guide.md");
    assert_mentions(
        "tool-author-guide.md",
        &tool,
        &[
            "## 10. Fetching a public https URL (`public` entries)",
            "`/<id>/<dns-name>[:port]/<rest>`",
            "https only",
            "IPv4 addresses only",
            "never follows a redirect",
            "a `Cookie`, `X-Forwarded-*` or `Referer` header you set reaches the third party unchanged",
            "| 401 | `missing capability token` / `invalid token` |",
            "| 403 | `credential not authorized` |",
            "| 403 | `destination not allowed` |",
            "| 502 | `upstream request failed` |",
        ],
    );
}

#[test]
fn the_changelog_records_the_public_entry_under_0_1_0_and_not_under_unreleased() {
    let doc = read_norm("CHANGELOG.md");
    let unreleased = section(&doc, "## [Unreleased]", "## [0.1.0]");
    let released = section(&doc, "## [0.1.0]", " ## [");
    let added = "Public egress: a catalog entry `{\"id\": \"...\", \"public\": {\"hosts\": [...] | \"any_public\": true";
    assert!(released.contains(added), "[0.1.0] has no public egress entry");
    assert!(!unreleased.contains("Public egress"), "[Unreleased] must stay empty until the tag exists");
    assert_mentions(
        "CHANGELOG.md [0.1.0]",
        released,
        &[
            "`/<id>/<dns-name>[:port]/<rest>`",
            "fifth arm",
            "refuses to start with a public entry and no `KUBECLAW_INTERNAL_RANGES`",
            "`auth_required` is true",
            "`kind=public",
            "ship the broker and coordinator together",
        ],
    );
}

#[test]
fn the_m2d_spec_records_that_hostname_destinations_are_now_public_entries() {
    let doc = read_norm("docs/specs/2026-09-24-v2-m2d-egress.md");
    assert_mentions(
        "2026-09-24-v2-m2d-egress.md",
        &doc,
        &["Superseded in part: hostname destinations on public hosts are `public` entries (`2026-10-24-v2-public-egress.md`); `Range` still refuses hostnames (E7)."],
    );
}

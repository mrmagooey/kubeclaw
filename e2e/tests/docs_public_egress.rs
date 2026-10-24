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
fn the_e2e_catalog_carries_the_two_public_entries_and_the_broker_would_boot_with_it() {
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

    assert!(find("public-probe").auth_required() && find("public-open").auth_required(), "never an open route");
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
        script.contains(r#"LEAF_SANS="DNS:api.acme.test,DNS:other.acme.test,DNS:pub.acme.test,DNS:x.pub.acme.test""#),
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

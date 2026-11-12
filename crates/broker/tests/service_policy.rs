//! The boundary policy file is parsed by the broker AND the coordinator from the same bytes (ConfigMap
//! `kubeclaw-service-policy`), so the file-level behaviour is pinned through the public API.
use kubeclaw_broker::service_policy::ServicePolicy;

fn write(dir: &tempfile::TempDir, body: &str) -> std::path::PathBuf {
    let p = dir.path().join("policy.json");
    std::fs::write(&p, body).unwrap();
    p
}

#[test]
fn the_documented_example_loads_and_admits_what_it_says() {
    let dir = tempfile::tempdir().unwrap();
    let p = write(
        &dir,
        r#"{"host_patterns": ["*.example.com", "api.acme.io"], "ports": [443],
            "max_services_per_user": 20, "allow_private_cidrs": []}"#,
    );
    let policy = ServicePolicy::load(&p).unwrap();
    assert!(policy.admits_host("api.example.com"));
    assert!(policy.admits_host("a.b.example.com"));
    assert!(policy.admits_host("api.acme.io"));
    assert!(
        !policy.admits_host("example.com"),
        "a wildcard needs at least one label"
    );
    assert!(!policy.admits_host("evil.io"));
    assert!(policy.admits_port(443));
    assert!(!policy.admits_port(8443));
    assert_eq!(policy.max_services_per_user, 20);
    assert!(policy.allow_private_cidrs.is_empty());
}

#[test]
fn defaults_apply_to_the_optional_fields_only() {
    let dir = tempfile::tempdir().unwrap();
    let policy =
        ServicePolicy::load(&write(&dir, r#"{"host_patterns": ["api.acme.io"]}"#)).unwrap();
    assert_eq!(policy.ports, vec![443]);
    assert_eq!(policy.max_services_per_user, 20);
    assert!(policy.allow_private_cidrs.is_empty());
}

#[test]
fn allow_private_cidrs_parse_as_ipv4_networks() {
    let dir = tempfile::tempdir().unwrap();
    let policy = ServicePolicy::load(&write(
        &dir,
        r#"{"host_patterns": ["*"], "allow_private_cidrs": ["192.168.49.2/32"]}"#,
    ))
    .unwrap();
    assert_eq!(
        policy.allow_private_cidrs,
        vec!["192.168.49.2/32".parse().unwrap()]
    );
}

#[test]
fn a_bad_file_is_an_error_naming_the_path_never_a_permissive_default() {
    let dir = tempfile::tempdir().unwrap();
    for (label, body) in [
        ("missing host_patterns", r#"{"ports":[443]}"#),
        ("empty host_patterns", r#"{"host_patterns": []}"#),
        ("not json", "host_patterns: []"),
        (
            "unknown field",
            r#"{"host_patterns":["a.io"],"hosts":["b.io"]}"#,
        ),
        (
            "bad cidr",
            r#"{"host_patterns":["a.io"],"allow_private_cidrs":["10.0.0.0/33"]}"#,
        ),
        (
            "ipv6 cidr",
            r#"{"host_patterns":["a.io"],"allow_private_cidrs":["fd00::/8"]}"#,
        ),
        ("zero port", r#"{"host_patterns":["a.io"],"ports":[0]}"#),
        ("empty ports", r#"{"host_patterns":["a.io"],"ports":[]}"#),
        (
            "zero quota",
            r#"{"host_patterns":["a.io"],"max_services_per_user":0}"#,
        ),
        ("mid wildcard", r#"{"host_patterns":["a.*.io"]}"#),
        ("partial wildcard", r#"{"host_patterns":["*foo.io"]}"#),
        ("double wildcard", r#"{"host_patterns":["*.*.io"]}"#),
        ("ip literal pattern", r#"{"host_patterns":["10.0.0.1"]}"#),
        ("empty pattern", r#"{"host_patterns":[""]}"#),
        ("scheme in pattern", r#"{"host_patterns":["https://a.io"]}"#),
    ] {
        let p = write(&dir, body);
        let err = ServicePolicy::load(&p).unwrap_err().to_string();
        assert!(
            err.contains("policy.json"),
            "{label}: error must name the file: {err}"
        );
    }
    let missing = dir.path().join("absent.json");
    assert!(ServicePolicy::load(&missing).is_err());
}

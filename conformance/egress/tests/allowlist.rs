use conformance_egress::cases;
use conformance_egress::{check_allowlist, Divergence, DIVERGENCES, KNOWN_PLANES};

#[test]
fn rust_plane_allow_list_is_empty() {
    assert!(DIVERGENCES.iter().all(|d| d.plane != "rust"));
}

#[test]
fn allow_list_names_only_existing_cases_and_known_planes() {
    check_allowlist(DIVERGENCES, &cases::all(), &KNOWN_PLANES).unwrap();
}

#[test]
fn check_allowlist_rejects_a_stale_entry() {
    let all = cases::all();
    let stale = [Divergence {
        plane: "envoy",
        case: "no_such_case",
        reason: "x",
    }];
    let err = check_allowlist(&stale, &all, &KNOWN_PLANES).unwrap_err();
    assert!(err.contains("no_such_case"), "{err}");

    let bad_plane = [Divergence {
        plane: "nginx",
        case: all[0].name,
        reason: "x",
    }];
    let err = check_allowlist(&bad_plane, &all, &KNOWN_PLANES).unwrap_err();
    assert!(err.contains("nginx"), "{err}");

    let no_reason = [Divergence {
        plane: "envoy",
        case: all[0].name,
        reason: " ",
    }];
    let err = check_allowlist(&no_reason, &all, &KNOWN_PLANES).unwrap_err();
    assert!(err.contains("empty reason"), "{err}");
}

#[test]
fn case_names_are_unique_snake_case() {
    let all = cases::all();
    let mut seen = std::collections::HashSet::new();
    for c in &all {
        assert!(seen.insert(c.name), "duplicate case {}", c.name);
        assert!(
            !c.name.is_empty()
                && c.name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
            "not snake_case: {}",
            c.name
        );
    }
}

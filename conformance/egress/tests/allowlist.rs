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

/// The body of `fn <name>(` up to the next top-level item.
fn case_source(name: &str) -> String {
    let needle = format!("fn {name}(");
    let src = cases::SOURCES
        .iter()
        .find(|s| s.contains(&needle))
        .unwrap_or_else(|| panic!("no source for {name}"));
    let start = src.find(&needle).unwrap();
    let rest = &src[start..];
    let end = rest.find("\n}\n").map_or(rest.len(), |e| e + 3);
    rest[..end].to_string()
}

#[test]
fn today_cases_are_registered_and_each_holds_a_spec_delta() {
    let all = cases::all();
    let mut named: Vec<&str> = all
        .iter()
        .map(|c| c.name)
        .filter(|n| n.contains("_today_"))
        .collect();
    let mut listed = cases::TODAY_CASES.to_vec();
    named.sort_unstable();
    listed.sort_unstable();
    assert_eq!(named, listed, "TODAY_CASES and the `_today_` names differ");
    for name in listed {
        assert!(
            case_source(name).contains("SPEC-DELTA:"),
            "{name} has no SPEC-DELTA assertion"
        );
    }
}

#[test]
fn spec_deltas_live_only_in_today_cases() {
    for src in cases::SOURCES {
        let mut rest: &str = src;
        while let Some(i) = rest.find("// SPEC-DELTA:") {
            let before = &rest[..i];
            let f = before.rfind("\nfn ").expect("inside a fn");
            let name = before[f + 4..].split('(').next().unwrap();
            assert!(
                cases::TODAY_CASES.contains(&name),
                "SPEC-DELTA inside {name}, which is not a `_today_` case"
            );
            rest = &rest[i + 1..];
        }
    }
}

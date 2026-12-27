//! Docs gate for the optional Envoy data plane (docs/specs/2026-12-19-v2-envoy-egress.md, N4 task 7): INSTALL has the operating
//! section with every topic an operator needs, the four broker variables have rows, the four reason lists name
//! `unsupported_position`, PROJECT-STATE names the state and the follow-ups, and the CHANGELOG orders the N4 lines after the
//! first N3 line. No cluster: string presence in the shipped files, whitespace-normalised.
mod support_docs;
use support_docs::{assert_heading, assert_mentions, assert_table_row, read_norm, read_raw};

#[test]
fn install_has_the_operating_section_with_every_required_topic() {
    assert_heading(
        "docs/INSTALL.md",
        &read_raw("docs/INSTALL.md"),
        "## Operating the Envoy data plane",
    );
    assert_mentions(
        "docs/INSTALL.md",
        &read_norm("docs/INSTALL.md"),
        &[
            "`deploy/components/envoy-egress`",
            "`broker.dataPlane`",
            "`--set broker.dataPlane=envoy`",
            "| envoy | 8443 | `http` |",
            "| envoy | 9006 | `envoy-stats` |",
            "| envoy | 9007 | `envoy-health` |",
            "| broker | 9008 | `broker-health` |",
            "| broker | 18443 |",
            "| broker | 18081 |",
            "`1536Mi`",
            "`503` with the body `overloaded`",
            "`kubectl rollout restart deployment/broker`",
            "one pod replacement",
            "`envoy-stats-ingress`",
            "`broker.envoy.statsIngress`",
            "`KUBECLAW_DYNAMIC_CA_BUNDLE`",
            "`envoy-roots` initContainer",
            "`e2e/manifests-envoy/broker-envoy-patch.yaml`",
            "`REGISTRY/kubeclaw-broker`",
            "`- name: broker` first",
            "must omit `protocol:`",
            "`broker.envoy.resources` must not be null",
            "`unsupported_position`",
            "`body`",
            "`basic`",
            "`json_body`",
            "Envoy dials one address; there is no multi-address fallback",
            "ND1",
            "ND2",
            "ND3",
            "ND4",
            "507 828",
            "`KUBECLAW_E2E_SUBNET`",
            "`--load-changed PROFILE`",
            "`KUBECLAW_E2E_DATA_PLANE=envoy`",
            "`docs/specs/2026-12-19-v2-envoy-egress.md`",
            "The approval UI renders the reason verbatim and needs no change.",
        ],
    );
}

#[test]
fn env_table_rows_for_the_four_broker_variables_and_empty_means_rust() {
    let raw = read_raw("docs/INSTALL.md");
    for var in [
        "KUBECLAW_BROKER_DATA_PLANE",
        "KUBECLAW_BROKER_AUTHZ_BIND",
        "KUBECLAW_BROKER_ROUTER_BIND",
        "KUBECLAW_BROKER_HEALTH_BIND",
    ] {
        assert_table_row("docs/INSTALL.md", &raw, &format!("| `{var}` |"));
    }
    assert_mentions(
        "docs/INSTALL.md",
        &read_norm("docs/INSTALL.md"),
        &[
            "| `KUBECLAW_BROKER_DATA_PLANE` | `rust` | `rust` or `envoy`. An empty value is `rust`; anything else is a startup error.",
            "| `KUBECLAW_BROKER_AUTHZ_BIND` | `127.0.0.1:18081` |",
            "| `KUBECLAW_BROKER_ROUTER_BIND` | `127.0.0.1:18443` |",
            "| `KUBECLAW_BROKER_HEALTH_BIND` | `0.0.0.0:9008` | Both data planes: the health-only listener",
            "Loopback only; a non-loopback address is a startup error.",
        ],
    );
}

#[test]
fn the_four_reason_lists_name_unsupported_position() {
    assert_mentions(
        "docs/INSTALL.md",
        &read_norm("docs/INSTALL.md"),
        &["`tls_failed`, `not_ipv4`, `unsupported_position` (Envoy data plane only: the entry's credential position reads the request body), `out_of_scope`", "`path_not_allowed` (a request rule of the entry or of the task target scope refused"],
    );
    assert_mentions(
        "docs/ADMIN-API.md",
        &read_norm("docs/ADMIN-API.md"),
        &["`not_ipv4`, `unsupported_position` (Envoy data plane only), `out_of_scope`", "`path_not_allowed` (a request rule of a catalog entry or of the task target scope refused the method or path), `job_ended`, `job_unknown`, `registry_unavailable`, `peer_mismatch` or `peer_unregistered`"],
    );
    assert_mentions(
        "docs/channel-adapter-guide.md",
        &read_norm("docs/channel-adapter-guide.md"),
        &["`not_ipv4`, `unsupported_position`, `out_of_scope`, `path_not_allowed`, `job_ended`, `job_unknown`, `registry_unavailable`, `peer_mismatch`, `peer_unregistered`, `network_policy`, `other`"],
    );
    assert_mentions(
        "channel.proto",
        &read_norm("crates/proto/proto/kubeclaw/channel/v1/channel.proto"),
        &["`not_ipv4`, `unsupported_position`, `out_of_scope`, `path_not_allowed`, `other`"],
    );
}

#[test]
fn project_state_names_n4_and_the_follow_ups() {
    assert_mentions(
        "docs/PROJECT-STATE.md",
        &read_norm("docs/PROJECT-STATE.md"),
        &[
            "**Envoy data plane (envoy-egress programme, N1 to N4)**",
            "`deploy/components/envoy-egress`",
            "`broker.dataPlane`",
            "the network-trusted entry kind (Cilium toFQDNs",
            "ext_proc body stamping",
            "`docs/specs/2026-12-20-v2-egress-path-rules-draft.md`",
        ],
    );
}

#[test]
fn changelog_orders_the_envoy_lines_after_the_first_n3_added_line() {
    let log = read_raw("CHANGELOG.md");
    let start = log.find("## [Unreleased]").expect("[Unreleased] heading");
    let end = log[start..]
        .find("\n## [0")
        .map_or(log.len(), |e| start + e);
    let section = &log[start..end];
    let added = section.find("### Added").expect("### Added");
    let entries: Vec<&str> = section[added..]
        .lines()
        .skip(1)
        .take_while(|l| !l.starts_with("### "))
        .filter(|l| l.starts_with("- "))
        .collect();
    assert!(
        entries[0].starts_with("- Operator change (broker, opt-in): an Envoy data plane"),
        "the first Added entry must be the N3 line, got {:?}",
        entries[0]
    );
    let pos = |needle: &str| {
        entries
            .iter()
            .position(|l| l.contains(needle))
            .unwrap_or_else(|| panic!("no Added entry mentions {needle}"))
    };
    for needle in [
        "`deploy/components/envoy-egress`",
        "`broker.dataPlane: envoy`",
        "`KUBECLAW_E2E_DATA_PLANE=envoy`",
    ] {
        assert!(pos(needle) > 0, "{needle} must follow the first N3 line");
    }
}

/// The text of INSTALL's "What differs from the Rust plane" section (up to the next `## ` or `### ` heading), whitespace-normalised.
fn differs_section() -> String {
    let raw = read_raw("docs/INSTALL.md");
    let head = "### What differs from the Rust plane";
    let start = raw
        .find(head)
        .expect("INSTALL has the What differs section");
    let rest = &raw[start + head.len()..];
    let end = rest
        .find("\n## ")
        .into_iter()
        .chain(rest.find("\n### "))
        .min()
        .unwrap_or(rest.len());
    support_docs::normalise(&rest[..end])
}

#[test]
fn what_differs_section_pins_the_security_text_and_the_spec_cross_reference() {
    assert_mentions(
        "INSTALL What differs section",
        &differs_section(),
        &[
            "OIDC sign-in configured through a body-position catalog entry",
            "does not work on the Envoy plane",
            "the stamped `:path` crosses 127.0.0.1 inside the pod",
            "It appears in no log line, metric, event or audit line.",
            "spec section 3.3, items 2 and 3",
            "`request_headers_timeout: 10s`",
            "no per-source connection limit",
        ],
    );
}

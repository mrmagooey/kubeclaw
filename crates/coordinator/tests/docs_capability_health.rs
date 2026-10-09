//! The G6c documentation pins (docs/specs/2026-10-08-v2-capability-health.md sections 15.2, 17, 18): operators and capability
//! authors copy these literals; the error vocabulary comes from the code itself so a renamed code fails here.
use kubeclaw_coordinator::capability::ErrorClass;

const AUTHOR: &str = include_str!("../../../docs/capability-author-guide.md");
const INSTALL: &str = include_str!("../../../docs/INSTALL.md");
const STATE: &str = include_str!("../../../docs/PROJECT-STATE.md");
const ROADMAP: &str = include_str!("../../../docs/plans/2026-10-04-v2-interface-gaps-roadmap.md");

#[test]
fn the_author_guide_documents_the_probe_contract() {
    let start = AUTHOR
        .find("### Health probes")
        .expect("the subsection exists");
    let end = AUTHOR
        .find("### The network")
        .expect("the next subsection exists");
    assert!(
        start < end,
        "Health probes sits in section 5h, after 'Verify the coordinator's calls'"
    );
    assert!(AUTHOR.find("### Verify the coordinator's calls").unwrap() < start);
    let section = &AUTHOR[start..end];
    for needle in [
        "kubeclaw-probe",
        "purpose",
        "probe",
        "initialize",
        "tools/list",
        "side-effect free",
        "uncharged",
        "cheap",
        "http_401",
        "reachable",
        "Do not look",
        "unreachable",
        "5xx",
        "30 s",
        "tools/call",
        r#"claims.purpose == "probe""#,
        "isError: true",
        "still probed every tick",
    ] {
        assert!(
            section.contains(needle),
            "the Health probes subsection lacks {needle:?}"
        );
    }
}

#[test]
fn the_install_guide_documents_states_the_breaker_recovery_and_every_code() {
    let heading = "### Capability health and the circuit breaker (G6c)";
    let start = INSTALL.find(heading).expect("the subsection exists");
    let end = INSTALL
        .find("### Third-party credentials for a workload capability (G6b)")
        .expect("the G6b subsection exists");
    assert!(start < end, "G6c health sits under 'Operating externally-deployed capabilities', before G6b credentials");
    assert!(
        INSTALL
            .find("## Operating externally-deployed capabilities (G6a)")
            .unwrap()
            < start
    );
    let section = &INSTALL[start..end];
    for needle in [
        "unknown",
        "healthy",
        "degraded",
        "unreachable",
        "registry list capability",
        "registry get capability",
        "kubeclaw-probe",
        "purpose=probe",
        "http_401",
        "your capability rejects probe tokens",
        "NetworkPolicy",
        "36 s",
        "migration 0032",
        "risk 227",
        "risk 228",
        "risk 229",
        "risk 230",
        "risk 231",
        "risk 232",
        "capability health changed",
        "a capability's tools vanished",
        "http_404",
        "`http_error`",
        "debug",
    ] {
        assert!(
            section.contains(needle),
            "the G6c INSTALL subsection lacks {needle:?}"
        );
    }
    // The vocabulary comes from the code.
    for class in [
        ErrorClass::ConnectRefused,
        ErrorClass::Dns,
        ErrorClass::Timeout,
        ErrorClass::Tls,
        ErrorClass::Connection,
        ErrorClass::McpError,
        ErrorClass::Unclassified,
    ] {
        let code = class.code(None);
        assert!(
            section.contains(&format!("`{code}`")),
            "the troubleshooting table lacks `{code}`"
        );
    }
    assert!(section.contains(&format!("`{}`", ErrorClass::Http5xx.code(Some(503)))));
    assert!(section.contains(&format!("`{}`", ErrorClass::InvalidResponse.code(None))));
}

#[test]
fn project_state_carries_risks_227_to_232_and_the_feature_row() {
    for n in 227..=232 {
        assert!(
            STATE.contains(&format!("\n{n}. **")),
            "PROJECT-STATE lacks risk {n}"
        );
    }
    assert!(STATE.contains("Capability health (G6c)"), "the feature row");
    assert!(STATE.contains("docs/specs/2026-10-08-v2-capability-health.md"));
    for kept in [
        "mTLS is G6c",
        "broker ingress policy (G6c)",
        "Admission-enforced variant: G6c",
    ] {
        // Risks 212/214/215 keep pointing at the part of G6c that did NOT ship; the roadmap row says so.
        assert!(
            STATE.contains(kept),
            "risk text for the deferred remainder must still be there: {kept:?}"
        );
    }
}

#[test]
fn the_roadmap_marks_g6c_health_done_and_names_the_remainder() {
    let row = ROADMAP
        .lines()
        .find(|l| l.starts_with("| G6c |"))
        .expect("the G6c row");
    assert!(row.contains("Health/readiness shipped"), "{row}");
    assert!(
        row.contains("mTLS") && row.contains("ingress policy"),
        "the remainder is named: {row}"
    );
    assert!(
        ROADMAP.contains("docs/specs/2026-10-08-v2-capability-health.md"),
        "the roadmap links the spec"
    );
    assert!(
        !ROADMAP.contains("| G6c, G7 | — | not started |"),
        "the status table moved on"
    );
}

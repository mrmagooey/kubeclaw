//! The G6b documentation pins (docs/specs/2026-10-08-v2-capability-credentials.md §18, §19): the author and operator docs
//! carry the literals a capability author or operator copies, PROJECT-STATE carries risks 221-226, and the roadmap says
//! what shipped and what moved to G6c. A test, not a convention: the docs are the interface to the revocation story.
use kubeclaw_coordinator::gateway::error::Reason;

const AUTHOR: &str = include_str!("../../../docs/capability-author-guide.md");
const INSTALL: &str = include_str!("../../../docs/INSTALL.md");
const STATE: &str = include_str!("../../../docs/PROJECT-STATE.md");
const ROADMAP: &str = include_str!("../../../docs/plans/2026-10-04-v2-interface-gaps-roadmap.md");

#[test]
fn the_author_guide_documents_third_party_credentials_and_the_new_refusal() {
    let start = AUTHOR
        .find("### Third-party credentials")
        .expect("the subsection exists");
    let end = AUTHOR
        .find("### Verify the coordinator's calls")
        .expect("the next subsection exists");
    assert!(
        start < end,
        "Third-party credentials sits inside section 5h, before the verify subsection"
    );
    let section = &AUTHOR[start..end];
    for needle in [
        "credentials",
        "at most 16",
        "credential:<id>",
        "svc:<capability>",
        "broker_token",
        "broker_expires_at",
        "x-kubeclaw-token",
        "<broker>/<entry-id>/",
        "base_url_envs",
        "GITHUB_API_BASE_URL",
        "credential not authorized",
        "your token names ids, never keys",
        "share the upstream quota",
        "withheld=",
        "not_granted",
        "not_in_catalog",
        "mode_not_usable",
        "over_cap",
        "audit authz --resource service-token:",
        "credential_check_unavailable",
        "exchange again",
        "reference/capability-external",
    ] {
        assert!(
            section.contains(needle),
            "the Third-party credentials subsection lacks {needle:?}"
        );
    }
    // The refusal code comes from the code itself, so a renamed code fails here; it is in the diagnosis table too.
    let table = &AUTHOR[AUTHOR
        .find("## 7. Diagnosing a refusal")
        .expect("section 7 exists")..];
    assert!(
        table.contains(Reason::CredentialCheckUnavailable.code()),
        "section 7 lacks the new code"
    );
    assert!(
        !AUTHOR.contains("declarative support is planned"), // single-line fragment (the G6a sentence is hard-wrapped, so a multi-word needle would pass vacuously)
        "the G6a sentence that G6b makes false is gone"
    );
}

#[test]
fn the_install_guide_documents_the_grant_the_audit_grammar_revocation_and_keyring_rotation() {
    let heading = "### Third-party credentials for a workload capability (G6b)";
    let start = INSTALL.find(heading).expect("the subsection exists");
    let end = INSTALL
        .find("## Open items carried from the design")
        .unwrap();
    assert!(start < end);
    let section = &INSTALL[start..end];
    for needle in [
        "credential:<id>",
        "binding create --role",
        "--subject svc:",
        "audit authz --resource service-token:",
        "audit authz --resource credential:",
        "exchanged;creds=",
        "withheld=",
        "not_granted",
        "not_in_catalog",
        "mode_not_usable",
        "over_cap",
        ",+N",
        "512",
        "credential_check_unavailable",
        "15 minutes",
        "service-token rotate",
        "user disable svc:",
        "risk 221",
        "risk 222",
        "risk 223",
        "risk 224",
        "risk 225",
        "risk 226",
        "mint-workload-token",
    ] {
        assert!(
            section.contains(needle),
            "the G6b INSTALL subsection lacks {needle:?}"
        );
    }
    // Section 12 points workload capabilities away from the hand-minted token.
    let s12 = &INSTALL[INSTALL
        .find("## 12. Register manifests and mint credentials")
        .unwrap()..INSTALL.find("## 13. Verify").unwrap()];
    assert!(
        s12.contains("legacy capabilities only"),
        "section 12 says mint-workload-token is for legacy capabilities"
    );
}

#[test]
fn project_state_carries_risks_221_to_226_and_relabels_what_moved_to_g6c() {
    for n in 221..=226 {
        assert!(
            STATE.contains(&format!("\n{n}. **")),
            "PROJECT-STATE lacks risk {n}"
        );
    }
    assert!(
        STATE.contains("Capability credentials (G6b)"),
        "the feature row"
    );
    for stale in [
        "mTLS is G6b",
        "broker ingress policy (G6b)",
        "Admission-enforced variant: G6b",
    ] {
        assert!(
            !STATE.contains(stale),
            "risk text still points at G6b: {stale:?}"
        );
    }
    assert!(
        STATE.contains("Resolved for workload capabilities by G6b"),
        "risk 217 is annotated"
    );
    assert!(STATE.contains("G6c"));
}

#[test]
fn the_roadmap_marks_g6b_as_credentials_and_adds_g6c() {
    assert!(ROADMAP.contains("| G6b |") && ROADMAP.contains("third-party credentials"));
    assert!(ROADMAP.contains("| G6c |") && ROADMAP.contains("health/readiness"));
    assert!(
        !ROADMAP.contains("| G6b, G7 | — | not started |"),
        "the status table moved on"
    );
}

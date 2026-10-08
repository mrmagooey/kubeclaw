//! The G6a documentation pins (docs/specs/2026-10-07-v2-workload-identity.md §19): the operator and author docs carry the
//! literals an operator copies (error codes, the label, the ClusterRole, the env var), and PROJECT-STATE carries risks
//! 211-220. A test, not a convention: the docs are the operator's only interface to the revocation story.
use kubeclaw_coordinator::gateway::error::Reason;

const AUTHOR: &str = include_str!("../../../docs/capability-author-guide.md");
const INSTALL: &str = include_str!("../../../docs/INSTALL.md");
const CHANNEL: &str = include_str!("../../../docs/channel-adapter-guide.md");
const STATE: &str = include_str!("../../../docs/PROJECT-STATE.md");
const ROADMAP: &str = include_str!("../../../docs/plans/2026-10-04-v2-interface-gaps-roadmap.md");

#[test]
fn the_author_guide_explains_deploying_with_its_own_chart_and_lists_the_new_refusals() {
    assert!(AUTHOR.contains("## 5h. Deploying your capability with its own chart"));
    let section =
        &AUTHOR[AUTHOR.find("## 5h.").unwrap()..AUTHOR.find("## 6. What to expect").unwrap()];
    for needle in [
        "audience: kubeclaw",
        "expirationSeconds: 600",
        "automountServiceAccountToken: false",
        "/kubeclaw-gateway/v1/service-token",
        r#"{"token":"#,
        "expires_in",
        "expires_at",
        "workload",
        "KUBECLAW_CAPABILITY_CA_BUNDLE",
        "kubeclaw.io/role: capability",
        "deploy/reference/capability-namespace-networkpolicy.yaml",
        "dedicated ServiceAccount",
        "/complete",
        "/delegation",
        "rotate",
        "user disable svc:",
        "manages no storage",
        "<service>.<namespace>.svc.cluster.local",
        "(#5b-verifying-the-identity-token)",
        "GET /keys",
        "/kubeclaw-gateway/v1/messages",
        "expires_at - 60",
        "reference/capability-external",
        "must grant `svc:<capability>` a role",
        "`408 request_timeout`",
        "`413 request_too_large`",
    ] {
        assert!(section.contains(needle), "section 5h lacks {needle:?}");
    }
    // The refusal codes come from the code itself, so a renamed code fails here.
    let table_start = AUTHOR.find("## 7. Diagnosing a refusal").unwrap();
    for code in [
        Reason::InvalidWorkloadToken.code(),
        Reason::ExchangeRateLimited {
            retry_after_secs: 1,
        }
        .code(),
        Reason::TokenReviewUnavailable.code(),
    ] {
        assert!(
            AUTHOR[table_start..].contains(code),
            "section 7 lacks {code}"
        );
        assert!(
            section.contains(code) || AUTHOR[..table_start].contains(code),
            "{code} unexplained"
        );
    }
}

#[test]
fn the_install_guide_documents_the_network_contract_rbac_tls_and_the_upgrade_checklist() {
    let heading = "## Operating externally-deployed capabilities (G6a)";
    assert!(INSTALL.contains(heading));
    let start = INSTALL.find(heading).unwrap();
    let end = INSTALL
        .find("## Open items carried from the design")
        .unwrap();
    let section = &INSTALL[start..end];
    for needle in [
        "kubectl get ns -L kubeclaw.io/capability-namespace",
        "kubectl -n acme-docs get pods -L kubeclaw.io/role",
        "service-token:unknown",
        "(capability-author-guide.md#7-diagnosing-a-refusal)",
        "risk 214",
        "kubeclaw.io/capability-namespace=true",
        "kubeclaw.io/role: capability",
        "system:auth-delegator",
        "kubeclaw-coordinator-auth-delegator",
        "Kubernetes 1.22",
        "authentication.kubernetes.io/pod-name",
        "deploy/reference/capability-namespace-networkpolicy.yaml",
        "advisory",
        "trust boundary",
        "KUBECLAW_CAPABILITY_CA_BUNDLE",
        "0031_workload_identity.sql",
        "kubeclaw-admin user disable svc:",
        "rotate",
        "service-token mint",
        "kubectl auth can-i create tokenreviews",
    ] {
        assert!(
            section.contains(needle),
            "INSTALL G6a section lacks {needle:?}"
        );
    }
}

#[test]
fn the_channel_guide_states_there_is_no_channel_to_capability_path() {
    assert!(CHANNEL.contains("no channel-to-capability path"));
}

#[test]
fn project_state_carries_risks_211_to_220_and_the_roadmap_splits_g6() {
    for n in 211..=220 {
        assert!(
            STATE.contains(&format!("\n{n}. **")),
            "risk {n} missing from PROJECT-STATE"
        );
    }
    assert!(!STATE.contains("\n221. **"), "risks stop at 220");
    assert!(STATE.contains("Workload identity (G6a)"), "the G6a row");
    assert!(ROADMAP.contains("G6a") && ROADMAP.contains("G6b"));
    assert!(
        !ROADMAP.contains("**Needs a user decision** (PVC option)"),
        "the storage question is closed"
    );
}

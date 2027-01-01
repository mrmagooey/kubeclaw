//! Docs gate for operator egress profiles (docs/specs/2026-10-26-v2-egress-profiles.md section 7). No cluster: string
//! presence in the shipped docs, whitespace-normalised and section-scoped.
mod support_docs;
use support_docs::{assert_mentions, read_norm};

/// The text from `heading` up to the next level-2 heading (the first ` ## ` after it), or the end.
fn section<'a>(name: &str, doc: &'a str, heading: &str) -> &'a str {
    let start = doc.find(heading).unwrap_or_else(|| panic!("{name}: the section {heading:?} is gone"));
    let rest = &doc[start + heading.len()..];
    &rest[..rest.find(" ## ").map_or(rest.len(), |i| i)]
}

#[test]
fn install_documents_the_file_the_policy_the_capabilities_the_update_procedure_and_the_risks() {
    let doc = read_norm("docs/INSTALL.md");
    assert_mentions(
        "INSTALL.md (Operating egress profiles)",
        section("INSTALL.md", &doc, "## Operating egress profiles"),
        &[
            "`KUBECLAW_EGRESS_PROFILES_PATH`",
            "{ \"profiles\": [",
            "exactly equal",
            "`kubeclaw.io/egress-profile`",
            "never creates or edits a NetworkPolicy that selects a profile label",
            "`dns`: `restricted` (default) or `cluster`",
            "`ClusterFirst`",
            "`ping`",
            "`net.ipv4.ping_group_range`",
            "`capabilities`",
            "`NET_RAW`",
            "setcap cap_net_raw+eip",
            "nosuid",
            "`allowPrivilegeEscalation: true`",
            "bounding set",
            "`requires_approval`",
            "kube-dns",
            "`ipBlock`",
            "`except`",
            "169.254.169.254/32",
            "Pod Security Admission `restricted`",
            "`baseline` only permits adding",
            "needs the namespace at Pod Security Admission `privileged`",
            "sets no PSA labels",
            "keeps the last valid version",
            "**a `subPath` mount never updates**",
            "`images`",
            "`kubeclaw_egress_profile_file_rejected`",
            "`kubeclaw_egress_profile_reloads_total{result=\"rejected\"}`",
            "Add the new digest next to the old one in the binding's `images`",
            "changed while this call was being started",
            "edit or delete your NetworkPolicy",
            "fail until",
            "in-flight Jobs run to their deadline",
            "not digest-pinned",
            "image-mismatch",
            "no per-connection audit",
            "CNI flow logs",
            "reopens DNS tunnelling",
            "enumerate cluster Services",
            "capabilities beyond `NET_RAW`",
            "unsupported",
            "tag immutability",
            "no progress channel",
            "8 MiB",
            "`tool output too large`",
            "scheduled",
            "### Tools that declare `network: \"profile\"`",
            "has network: profile but no egress profile binds it; the operator must bind it before the tool can run",
            "network is profile but no egress profile binds tool '<name>'; calls will be refused until one does",
            "declares network: profile but no egress profile binds it; its calls are refused until one does",
            "or refused when the tool declares `network: \"profile\"`",
            "`0134_tool_network.sql`",
        ],
    );
    assert_mentions("INSTALL.md (env table)", &doc, &["| `KUBECLAW_EGRESS_PROFILES_PATH` | unset |"]);
}

#[test]
fn project_state_carries_the_egress_profile_reload_risks() {
    let doc = read_norm("docs/PROJECT-STATE.md");
    assert_mentions(
        "PROJECT-STATE.md (risks 629 to 631)",
        &doc,
        &[
            "629. **A narrowed or removed egress profile binding does not stop pods already running (egress profile reload).**",
            "630. **Replicas apply a changed profiles file at different moments (egress profile reload).**",
            "631. **Every image listed in a binding gets the profile (egress profile reload).**",
        ],
    );
}

#[test]
fn the_tool_author_guide_has_the_raw_network_section_with_the_nmap_walkthrough() {
    let doc = read_norm("docs/tool-author-guide.md");
    assert_mentions(
        "tool-author-guide.md (section 11)",
        section("tool-author-guide.md", &doc, "## 11. Tools that need raw network access"),
        &[
            "egress profile",
            "cannot ask for it",
            "RUN setcap cap_net_raw+eip /usr/bin/nmap",
            "background",
            "`background.deadline_seconds`",
            "no progress channel",
            "compact summary",
            "nmap -oX",
            "chunk",
            "`tool output too large`",
            "no partial result",
            "`requires_approval`",
            "tell the operator which profile settings the tool needs",
            "`\"network\": \"profile\"`",
            "has network: profile but no egress profile binds it",
        ],
    );
    assert_mentions(
        "tool-author-guide.md (section 2)",
        section("tool-author-guide.md", &doc, "## 2. The manifest"),
        &["| `network` | `\"profile\"` | no | absent |"],
    );
    assert_mentions(
        "tool-author-guide.md (section 12)",
        section("tool-author-guide.md", &doc, "## 12. Failures: what the model sees and what the user is told"),
        &["has network: profile but no egress profile binds it; ...`"],
    );
}

#[test]
fn the_architecture_and_background_specs_carry_the_amendments() {
    let arch = read_norm("docs/specs/2026-09-12-v2-architecture-design.md");
    assert_mentions(
        "architecture spec 3.1",
        &arch,
        &[
            "Amended 2026-10-26 (egress profiles,",
            "binds the tool's image to an egress profile",
            "The manifest still cannot declare raw egress hosts",
            "docs/specs/2026-10-26-v2-egress-profiles.md",
        ],
    );
    assert_mentions(
        "architecture spec 3.2",
        &arch,
        &["Amendment (2026-10-26, egress profiles)", "`dns: cluster`", "`ClusterFirst`"],
    );
    let bg = read_norm("docs/specs/2026-10-07-v2-background-tool-jobs.md");
    assert_mentions(
        "background-jobs D10",
        &bg,
        &["DNS only, unless the operator binds the tool's image to an egress profile"],
    );
    assert!(
        !bg.contains("Invariants: T3 egress is broker plus DNS only; `activeDeadlineSeconds`"),
        "the unamended D10 wording is still present"
    );
}

#[test]
fn the_policy_and_egress_test_comments_name_the_profile_exception() {
    let netpol = read_norm("deploy/base/networkpolicy.yaml");
    assert_mentions(
        "deploy/base/networkpolicy.yaml",
        &netpol,
        &["egress profile", "kubeclaw.io/egress-profile", "the operator's own NetworkPolicy"],
    );
    let egress = read_norm("e2e/tests/egress.rs");
    assert_mentions("e2e/tests/egress.rs", &egress, &["egress profile", "e2e/tests/egress_profiles.rs"]);
}

#[test]
fn changelog_and_project_state_record_the_feature_and_its_risks() {
    let changelog = read_norm("CHANGELOG.md");
    assert_mentions(
        "CHANGELOG.md",
        section("CHANGELOG.md", &changelog, "## [0.1.0]"),
        &[
            "Operator egress profiles",
            "`KUBECLAW_EGRESS_PROFILES_PATH`",
            "`kubeclaw.io/egress-profile`",
            "`NET_RAW`",
            "fails closed",
            "tool-http-get",
        ],
    );
    let state = read_norm("docs/PROJECT-STATE.md");
    assert_mentions(
        "PROJECT-STATE.md",
        &state,
        &[
            "Note (egress profiles, 2026-10-26)",
            "merged to `v2`",
            "tool-pod programme item 4 of 5",
            "`baseline` does not allow adding NET_RAW",
            "no per-connection audit",
            "reopens DNS tunnelling",
            "bypasses the broker",
            "PSA",
            "tag bindings",
            "unsupported",
        ],
    );
}

#[test]
fn the_declared_profile_requirement_is_in_the_spec_the_admin_api_and_the_changelog() {
    let spec = read_norm("docs/specs/2026-10-26-v2-egress-profiles.md");
    assert_mentions(
        "egress profiles spec",
        &spec,
        &[
            "## Amendment (2027-01-01, declared profile requirement)",
            "It declares a requirement only",
            "a manifest may declare that the tool needs a binding; that still cannot request or move one",
        ],
    );
    let api = read_norm("docs/ADMIN-API.md");
    assert_mentions(
        "ADMIN-API.md (PUT tool)",
        &api,
        &["The optional `network` (only `\"profile\"`; any other value is refused with `400`)"],
    );
    let changelog = read_norm("CHANGELOG.md");
    assert_mentions(
        "CHANGELOG.md",
        &changelog,
        &["- Tool manifests: optional `network: \"profile\"` declares that the tool needs an operator egress profile"],
    );
}

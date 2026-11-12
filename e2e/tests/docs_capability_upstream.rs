//! Docs gate for capability `upstream` (docs/specs/2026-11-09-v2-capability-upstream.md section 6). No cluster: string presence in the
//! shipped docs, whitespace-normalised, plus the seven refusal templates and the warning compared with the validation source.
use std::path::PathBuf;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent().expect("e2e crate has a parent").to_path_buf()
}
fn read_raw(rel: &str) -> String {
    std::fs::read_to_string(repo_root().join(rel)).unwrap_or_else(|e| panic!("reading {rel}: {e}"))
}
fn read_norm(rel: &str) -> String {
    read_raw(rel).split_whitespace().collect::<Vec<_>>().join(" ")
}
fn assert_mentions(name: &str, doc: &str, needles: &[&str]) {
    let missing: Vec<&&str> = needles.iter().filter(|n| !doc.contains(**n)).collect();
    assert!(missing.is_empty(), "{name} does not mention: {missing:?}");
}
fn slug(heading: &str) -> String {
    heading.trim().to_lowercase().chars().filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_' || *c == ' ').map(|c| if c == ' ' { '-' } else { c }).collect()
}
fn anchors_of(rel: &str) -> Vec<String> {
    let mut in_fence = false;
    let mut out = Vec::new();
    for line in read_raw(rel).lines() {
        if line.starts_with("```") {
            in_fence = !in_fence;
        } else if !in_fence && line.starts_with('#') {
            out.push(slug(line.trim_start_matches('#')));
        }
    }
    out
}

const GUIDE: &str = "docs/capability-author-guide.md";
const ADMIN: &str = "docs/ADMIN-API.md";
const HEADING: &str = "## 5k-1. Registering a third-party MCP server (`upstream`)";
const ANCHOR: &str = "5k-1-registering-a-third-party-mcp-server-upstream";

fn section() -> String {
    let guide = read_norm(GUIDE);
    let start = guide.find(HEADING).expect("the guide has no section 5k-1");
    let rest = &guide[start..];
    let tail = &rest[HEADING.len()..];
    rest[..HEADING.len() + tail.find("## ").expect("a heading follows 5k-1")].to_string()
}

/// The seven refusals and the warning as users read them (`<id>` placeholders), and as the source formats them.
const DOC_TEXTS: [&str; 9] = [
    "upstream credential <id> is not in the broker catalog",
    "upstream credential <id> is a <kind> entry; upstream needs a host entry",
    "endpoint <scheme>://<host>:<port> does not match upstream credential <id> (<scheme>://<host>:<port>)",
    "endpoint is not a valid URL",
    "endpoint must not contain userinfo",
    "endpoint must not contain a fragment",
    "upstream cannot be combined with <field>",
    "invalid_manifest",
    "endpoint host <host> is not a cluster service name: the KubeClaw identity token for this capability is sent to it; register a third-party server with upstream",
];
const SOURCE_TEXTS: [&str; 8] = [
    "upstream credential {id} is not in the broker catalog",
    "upstream credential {id} is a {} entry; upstream needs a host entry",
    "endpoint {e_scheme}://{e_host}:{e_port} does not match upstream credential {id} ({entry_scheme}://{host}:{port})",
    "endpoint is not a valid URL",
    "endpoint must not contain userinfo",
    "endpoint must not contain a fragment",
    "upstream cannot be combined with {field}",
    "endpoint host {host} is not a cluster service name: the KubeClaw identity token for this capability is sent to it; register a third-party server with upstream",
];

#[test]
fn the_guide_section_explains_the_catalog_entry_the_manifest_and_what_is_sent() {
    let s = section();
    assert_mentions(
        "guide 5k-1",
        &s,
        &[
            "\"upstream\": { \"credential\": \"mcp-static\" }", "catalog `Host` entry", "credential_ref", "position",
            "no `Authorization` identity bearer", "no `x-kubeclaw-delegation`", "no `x-kubeclaw-user-credentials`", "no `kubeclaw/*` key",
            "`approval_tools`", "`parallel_tools`", "per-tool grants",
            "hooks", "user_credentials", "credentials", "uses", "identity_claims", "workload",
            "5k", "per-user", "One shared upstream account",
        ],
    );
}

#[test]
fn the_guide_states_the_trust_model_the_task_consequences_and_the_mail_stance() {
    let s = section();
    assert_mentions(
        "guide 5k-1",
        &s,
        &[
            "`admin:capabilities`", "any `Host` entry", "the same trust as `credentials`",
            "starts no task", "no notice", "no truncation line", "background tasks and joins do not apply",
            "broker refusal", "names the entry", "last_error", "Do not put a secret in the endpoint's query string", "Register a capability with `upstream` only after every coordinator replica",
            "mail goes through an HTTP mail API", "SMTP AUTH", "is not provided",
            "not a cluster service name", "register a third-party server with upstream", "two-label host",
        ],
    );
}

#[test]
fn the_admin_api_documents_the_field_the_seven_refusals_in_order_and_the_warning() {
    let admin = read_norm(ADMIN);
    let mut needles: Vec<&str> = vec!["| `upstream` |"];
    needles.extend(DOC_TEXTS);
    assert_mentions("ADMIN-API.md", &admin, &needles);
    // The refusals appear in the implementation's order, searching from the `upstream` row so earlier prose cannot satisfy it.
    let row = &admin[admin.find("| `upstream` |").unwrap()..];
    let order = [
        "is not in the broker catalog", "needs a host entry", "endpoint is not a valid URL", "does not match upstream credential",
        "endpoint must not contain userinfo", "endpoint must not contain a fragment", "upstream cannot be combined with",
    ];
    let mut last = 0;
    for (i, t) in order.iter().enumerate() {
        let at = row.find(t).unwrap_or_else(|| panic!("ADMIN-API.md upstream row lacks {t:?}"));
        assert!(i == 0 || at > last, "ADMIN-API.md lists {t:?} out of the implementation's order");
        last = at;
    }
    assert!(admin.contains(&format!("capability-author-guide.md#{ANCHOR}")), "ADMIN-API.md must link the guide section");
}

#[test]
fn install_and_the_tool_guide_cover_broker_egress_for_remote_mcp_hosts_and_the_mail_stance() {
    assert_mentions("INSTALL.md", &read_norm("docs/INSTALL.md"), &["remote MCP host", "`broker-egress`", "upstream", "capability-author-guide.md"]);
    assert_mentions("tool-author-guide.md", &read_norm("docs/tool-author-guide.md"), &["mail goes through an HTTP mail API", "SMTP AUTH", "`Host` entry", "is not provided"]);
}

#[test]
fn changelog_state_and_code_map_record_the_feature() {
    let changelog = read_norm("CHANGELOG.md");
    let released = &changelog[changelog.find("## [0.1.0]").expect("a 0.1.0 section")..];
    assert_mentions("CHANGELOG.md [0.1.0]", released, &["`upstream`", "migration `0066`", "capability-author-guide.md", "Upgrade note: register a capability with upstream only after every coordinator replica"]);
    let state = read_norm("docs/PROJECT-STATE.md");
    assert_mentions(
        "PROJECT-STATE.md",
        &state,
        &[
            "docs/specs/2026-11-09-v2-capability-upstream.md", "warning, not a refusal, for non-cluster endpoints",
            "admin PUT implies use of any `Host` credential", "no tasks or notices from upstream capabilities",
            "per-user upstream keys", "OAuth", "`smtp` entry kind", "per-entry allow flag",
            "crates/coordinator/src/capability/mcp.rs", "two-label host",
            "register `upstream` only after every coordinator replica runs this release", "names the principal `coordinator`, not the user", "do not put a secret in the endpoint query string",
        ],
    );
}

#[test]
fn the_documented_texts_match_the_validation_source_and_the_anchor_resolves() {
    let src = read_raw("crates/coordinator/src/admin/validation.rs");
    let missing: Vec<&&str> = SOURCE_TEXTS.iter().filter(|t| !src.contains(**t)).collect();
    assert!(missing.is_empty(), "validation.rs does not format: {missing:?}");
    assert!(src.contains("\"invalid_manifest\"") || read_raw("crates/coordinator/src/admin/registry_routes.rs").contains("\"invalid_manifest\""));
    assert!(anchors_of(GUIDE).iter().any(|a| a == ANCHOR), "the guide has no heading with anchor {ANCHOR}");
}

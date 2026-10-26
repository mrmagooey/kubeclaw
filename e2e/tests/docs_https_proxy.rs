//! Docs gate for the HTTPS_PROXY feature (docs/specs/2026-10-25-v2-https-proxy.md section 8). No cluster: string presence in
//! the shipped docs, whitespace-normalised and section-scoped.
use std::path::PathBuf;

fn read_norm(rel: &str) -> String {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent().expect("e2e crate has a parent").to_path_buf();
    std::fs::read_to_string(root.join(rel))
        .unwrap_or_else(|e| panic!("reading {rel}: {e}"))
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}
fn assert_mentions(name: &str, doc: &str, needles: &[&str]) {
    let missing: Vec<&&str> = needles.iter().filter(|n| !doc.contains(**n)).collect();
    assert!(missing.is_empty(), "{name} does not mention: {missing:?}");
}
/// The text from `heading` up to the next heading of the same or a higher level (`## ` or `# `), or the end.
fn section<'a>(name: &str, doc: &'a str, heading: &str) -> &'a str {
    let start = doc.find(heading).unwrap_or_else(|| panic!("{name}: the section {heading:?} is gone"));
    let rest = &doc[start + heading.len()..];
    &rest[..rest.find(" ## ").map_or(rest.len(), |i| i)]
}

#[test]
fn the_tool_author_guide_documents_the_proxy_env_clients_and_refusals() {
    let doc = read_norm("docs/tool-author-guide.md");
    assert_mentions(
        "tool-author-guide.md (section 10)",
        section("tool-author-guide.md", &doc, "## 10. Fetching a public https URL"),
        &[
            "### Standard clients: `HTTPS_PROXY`",
            "`KUBECLAW_BROKER_PROXY_URL`",
            "`HTTPS_PROXY` and `https_proxy`",
            "`http://kubeclaw:$(KUBECLAW_PROXY_TOKEN)@<broker host>:<port>`",
            "`KUBECLAW_PROXY_TOKEN`",
            "curl, git, pip, Go `net/http`, Python `requests` and `httpx`, and Node with an env-proxy agent",
            "https only",
            "`HTTP_PROXY` is not set",
            "A tool trusts public CAs itself",
            "`407` no credential",
            "`403` host or port outside every entry in your `credentials`",
            "`503` more than 32 open tunnels for one principal and entry",
            "`502` the broker could not reach the address",
            "an in-cluster `https://` name is refused",
            "do not print the environment",
            "`HTTPS_PROXY`, `https_proxy` and `KUBECLAW_PROXY_TOKEN` are reserved",
        ],
    );
}

#[test]
fn install_documents_the_variable_the_warning_the_risks_and_the_cap() {
    let doc = read_norm("docs/INSTALL.md");
    assert_mentions(
        "INSTALL.md (Tool Job HTTPS_PROXY)",
        section("INSTALL.md", &doc, "### Tool Job HTTPS_PROXY (CONNECT to public entries)"),
        &[
            "`KUBECLAW_BROKER_PROXY_URL`",
            "`http://<host>:<port>`",
            "no userinfo",
            "Unset means no injection",
            "the coordinator logs one WARN at startup",
            "`deploy/base` sets it",
            "There is no NetworkPolicy change",
            "32 concurrent tunnels per principal and entry",
            "concurrent Jobs of one principal share the cap",
            "opaque to the broker",
            "domain fronting",
            "prefer `hosts` over `any_public`",
            "can be echoed by a tool",
        ],
    );
    assert_mentions(
        "INSTALL.md (environment reference)",
        section("INSTALL.md", &doc, "## Environment variable reference"),
        &["| `KUBECLAW_BROKER_PROXY_URL` |"],
    );
}

#[test]
fn the_capability_guide_says_a_broker_token_naming_a_public_entry_can_connect() {
    let doc = read_norm("docs/capability-author-guide.md");
    assert_mentions(
        "capability-author-guide.md (5h)",
        section("capability-author-guide.md", &doc, "## 5h. Deploying your capability with its own chart"),
        &[
            "### CONNECT to a public host",
            "`Proxy-Authorization: Basic`",
            "any username",
            "`x-kubeclaw-token`",
            "A tunnel token never opens a public CONNECT",
        ],
    );
}

#[test]
fn changelog_and_project_state_record_the_feature() {
    let changelog = read_norm("CHANGELOG.md");
    assert_mentions(
        "CHANGELOG.md",
        section("CHANGELOG.md", &changelog, "## [0.1.0]"),
        &[
            "HTTPS_PROXY for tool Jobs",
            "`KUBECLAW_BROKER_PROXY_URL`",
            "`407`",
            "kind=public",
            "`KUBECLAW_PROXY_TOKEN`",
            "is no longer 404",
        ],
    );
    let state = read_norm("docs/PROJECT-STATE.md");
    assert_mentions(
        "PROJECT-STATE.md",
        &state,
        &["Note (HTTPS_PROXY, 2026-10-25)", "implemented on `feat/https-proxy`", "opaque stream", "token echo"],
    );
}

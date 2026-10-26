//! Docs gate for tcp catalog entries (docs/specs/2026-10-26-v2-tcp-entries.md section 8). No cluster: string presence in the
//! shipped docs, whitespace-normalised and section-scoped.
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
/// The text from `heading` up to the next level-2 heading (the first ` ## ` after it), or the end; `###` subsections stay inside.
fn section<'a>(name: &str, doc: &'a str, heading: &str) -> &'a str {
    let start = doc.find(heading).unwrap_or_else(|| panic!("{name}: the section {heading:?} is gone"));
    let rest = &doc[start + heading.len()..];
    &rest[..rest.find(" ## ").map_or(rest.len(), |i| i)]
}

#[test]
fn install_documents_the_tcp_arm_the_rules_the_egress_policy_and_the_risks() {
    let doc = read_norm("docs/INSTALL.md");
    assert_mentions(
        "INSTALL.md (A tcp entry)",
        section("INSTALL.md", &doc, "### A `tcp` entry (raw TCP CONNECT)"),
        &[
            "\"tcp\": { \"hosts\": [\"db.corp.example\"], \"cidrs\": [\"198.51.100.0/24\"], \"ports\": [5432] }",
            "`ports` is required",
            "is required (1..65535, no default)",
            "At least one of `hosts` and `cidrs`",
            "a bare `*` is refused",
            "`cidrs` does not confine names",
            "is dialled, because naming the host is the grant",
            "`KUBECLAW_INTERNAL_RANGES`",
            "A cidr that overlaps (contains or is contained in) any denied range is refused",
            "`0x7f.1`",
            "never a literal",
            "shadowed",
            "CONNECT only",
            "answered like an unknown id",
            "32 concurrent",
            "`kind=tcp`",
            "`broker-egress-tcp`",
            "Opaque to the broker",
            "300 s idle",
        ],
    );
    assert_mentions(
        "INSTALL.md (Tool Job HTTPS_PROXY)",
        section("INSTALL.md", &doc, "### Tool Job HTTPS_PROXY (CONNECT to public entries)"),
        &["`KUBECLAW_PROXY_HOSTPORT`", "`public` or `tcp` entry", "public or tcp entries"],
    );
    assert_mentions("INSTALL.md (env table)", &doc, &["| `KUBECLAW_BROKER_PROXY_URL` | unset |"]);
    let row = doc.split("| `KUBECLAW_BROKER_PROXY_URL` | unset |").nth(1).expect("row").split(" | all").next().unwrap();
    assert!(row.contains("`tcp`"), "the env-table row must mention tcp: {row}");
}

#[test]
fn the_tool_author_guide_documents_the_variable_the_recipes_the_image_and_the_idle_timeout() {
    let doc = read_norm("docs/tool-author-guide.md");
    assert_mentions(
        "tool-author-guide.md (section 10)",
        section("tool-author-guide.md", &doc, "## 10. Fetching a public https URL"),
        &[
            "### Non-URL clients and `tcp` entries",
            "`KUBECLAW_PROXY_HOSTPORT`",
            "`HTTPS_PROXY`, `https_proxy`, `KUBECLAW_PROXY_TOKEN` and `KUBECLAW_PROXY_HOSTPORT` are reserved",
            "socat TCP-LISTEN:",
            "PROXY:",
            "proxyauth=kubeclaw:$KUBECLAW_PROXY_TOKEN",
            "ncat --proxy $KUBECLAW_PROXY_HOSTPORT --proxy-type http --proxy-auth kubeclaw:$KUBECLAW_PROXY_TOKEN",
            "`ProxyCommand`",
            "`core.sshCommand`",
            "curl --proxytunnel",
            "the tool image must contain socat or ncat",
            "RUN apk add --no-cache socat",
            "an IPv4 literal is admitted only by a `tcp` entry's `cidrs`",
            "fail with 403 from the proxy",
            "300 seconds",
            "`ServerAliveInterval=60`",
            "`keepalives_idle`",
            "a TCP keepalive is not application data",
        ],
    );
}

#[test]
fn the_capability_guide_says_tcp_entries_work_with_the_broker_token() {
    let doc = read_norm("docs/capability-author-guide.md");
    assert_mentions(
        "capability-author-guide.md (CONNECT to a public host)",
        section("capability-author-guide.md", &doc, "### CONNECT to a public host"),
        &["`tcp` catalog entry", "raw TCP", "the same broker token"],
    );
}

#[test]
fn the_item_2_spec_carries_the_literal_amendment() {
    let spec = read_norm("docs/specs/2026-10-25-v2-https-proxy.md");
    assert_mentions(
        "https-proxy spec",
        &spec,
        &["never an IP literal for a public entry; a literal is admitted only by a tcp entry's `cidrs`"],
    );
    assert!(
        !spec.contains("must be a DNS name (`dynamic::validate_host`), never an IP literal, and is matched"),
        "the unamended H7 wording is still present"
    );
}

#[test]
fn changelog_and_project_state_record_the_feature() {
    let changelog = read_norm("CHANGELOG.md");
    assert_mentions(
        "CHANGELOG.md",
        section("CHANGELOG.md", &changelog, "## [0.1.0]"),
        &["`tcp` catalog entries", "`KUBECLAW_PROXY_HOSTPORT`", "`kind=tcp`", "sixth"],
    );
    let state = read_norm("docs/PROJECT-STATE.md");
    assert_mentions(
        "PROJECT-STATE.md",
        &state,
        &[
            "Note (tcp entries, 2026-10-26)",
            "implemented on `feat/tcp-entries`",
            "opaque stream",
            "`cidrs` does not confine names",
            "300 s idle",
            "socat or ncat",
        ],
    );
}

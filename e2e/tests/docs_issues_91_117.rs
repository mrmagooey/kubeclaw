//! Docs gate for the capability documentation pass (#93 #96 #97 #98 #99 #101 #105 #107 #108 #111 #112 #113 #114 #117). No
//! cluster: string presence in the shipped docs, whitespace-normalised so a re-wrap does not break it. Values that the docs
//! quote are also read out of the Rust source, so a constant that changes fails here instead of leaving the guide wrong.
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
fn fold(s: &str) -> String { s.replace('`', "").to_lowercase() }
fn assert_absent(name: &str, doc: &str, needles: &[&str]) {
    let d = fold(doc);
    let present: Vec<&&str> = needles.iter().filter(|n| d.contains(&fold(n))).collect();
    assert!(present.is_empty(), "{name} still contains stale text: {present:?}");
}
/// The text after `const NAME` up to the end of that statement, from a Rust source file.
fn const_decl(rel: &str, name: &str) -> String {
    let src = read_raw(rel);
    let marker = format!("const {name}");
    let at = src.find(&marker).unwrap_or_else(|| panic!("{rel} has no `{marker}`"));
    let rest = &src[at..];
    rest[..rest.find(';').expect("statement end")].to_string()
}
/// The first run of digits after the `=` of a const declaration.
fn const_number(rel: &str, name: &str) -> u64 {
    let decl = const_decl(rel, name);
    let after = &decl[decl.find('=').expect("const has a value")..];
    let digits: String = after.chars().skip_while(|c| !c.is_ascii_digit()).take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().unwrap_or_else(|_| panic!("no number in {decl}"))
}

const MCP: &str = "crates/coordinator/src/capability/mcp.rs";
const CAP_MOD: &str = "crates/coordinator/src/capability/mod.rs";
const HOOKS: &str = "crates/coordinator/src/turn/hooks.rs";
const GUIDE: &str = "docs/capability-author-guide.md";
const SERVER: &str = "docs/capability-server-guide.md";

/// Asserts a code constant still has the value the guide quotes; the message says which doc to update.
fn assert_const(actual: u64, quoted: u64, name: &str, doc_hint: &str) {
    assert_eq!(actual, quoted, "code constant {name} is now {actual}: update {doc_hint} (it quotes {quoted})");
}

/// GitHub-style heading slug: lower case, drop everything but letters, digits, `-`, `_` and spaces, spaces to `-`.
fn slug(heading: &str) -> String {
    heading
        .trim()
        .to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_' || *c == ' ')
        .map(|c| if c == ' ' { '-' } else { c })
        .collect()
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
/// Every relative link in `rel` (a docs/ file) whose file or `#anchor` does not resolve.
fn broken_links(rel: &str) -> Vec<String> {
    let text = read_raw(rel);
    let dir = std::path::Path::new(rel).parent().unwrap().to_path_buf();
    let mut bad = Vec::new();
    for part in text.split("](").skip(1) {
        let Some(end) = part.find(')') else { continue };
        let target = &part[..end];
        if target.starts_with("http") || target.contains(' ') || target.is_empty() {
            continue;
        }
        let (file, anchor) = match target.split_once('#') {
            Some((f, a)) => (f, Some(a)),
            None => (target, None),
        };
        let file_rel = if file.is_empty() { rel.to_string() } else { dir.join(file).to_string_lossy().into_owned() };
        if !repo_root().join(&file_rel).is_file() {
            bad.push(format!("{target}: no file {file_rel}"));
            continue;
        }
        if let Some(a) = anchor {
            if !anchors_of(&file_rel).iter().any(|h| h == a) {
                bad.push(format!("{target}: no heading with that anchor in {file_rel}"));
            }
        }
    }
    bad
}

#[test]
fn the_probe_can_see_a_stale_string_and_a_missing_one() {
    // Positive control for every absence/presence assertion below.
    let doc = "Calling them is `cycle 2`.";
    assert!(std::panic::catch_unwind(|| assert_absent("doc", doc, &["calling them is cycle 2"])).is_err());
    assert!(std::panic::catch_unwind(|| assert_mentions("doc", doc, &["no such text"])).is_err());
    assert_eq!(const_number(CAP_MOD, "MAX_RESPONSE_BYTES"), 1024, "first number of `1024 * 1024`");
    // And the link checker can see a bad anchor and a good one.
    assert_eq!(slug("5h. Deploying your capability (own chart)"), "5h-deploying-your-capability-own-chart");
    assert!(anchors_of(GUIDE).contains(&"5g-background-tasks".to_string()));
    assert!(!anchors_of(GUIDE).contains(&"5z-nothing".to_string()));
}

#[test]
fn relative_links_and_anchors_in_the_capability_guides_resolve() {
    for rel in [SERVER, GUIDE] {
        let bad = broken_links(rel);
        assert!(bad.is_empty(), "{rel} has links that do not resolve (a heading was renamed?): {bad:?}");
    }
}

#[test]
fn the_coordinator_client_section_states_the_values_the_code_uses() {
    let guide = read_norm(GUIDE);
    let start = guide.find("## 5i. What the coordinator sends you").expect("update docs/capability-author-guide.md: section 5i is gone");
    let section = &guide[start..];
    let section = &section[..section.find("## 5j.").expect("5j follows 5i")];

    let hint = "docs/capability-author-guide.md section 5i";
    assert!(const_decl(MCP, "MCP_PROTOCOL_VERSION").contains("\"2025-06-18\""), "protocol version changed: update {hint}");
    assert_const(const_number(CAP_MOD, "CAPABILITY_CALL_TIMEOUT"), 120, "CAPABILITY_CALL_TIMEOUT (s)", hint);
    assert_const(const_number(MCP, "MAX_LIST_PAGES"), 20, "MAX_LIST_PAGES", hint);
    assert_const(const_number(MCP, "LIST_TOOLS_DEADLINE"), 4, "LIST_TOOLS_DEADLINE (s)", hint);
    assert_const(const_number(MCP, "MAX_TOOLS_PER_CAPABILITY"), 1000, "MAX_TOOLS_PER_CAPABILITY", hint);
    assert_const(const_number(MCP, "CANCEL_NOTIFY_TIMEOUT"), 2, "CANCEL_NOTIFY_TIMEOUT (s)", hint);
    assert!(const_decl(CAP_MOD, "MAX_RESPONSE_BYTES").contains("1024 * 1024"), "the response cap is no longer 1 MiB: update {hint}");
    assert!(read_raw("crates/coordinator/src/turn/tools.rs").contains("fn is_valid_model_tool_name"), "tool-name rule moved: re-check {hint}");

    assert_mentions(hint, section, &[
        "2025-06-18", "text/event-stream", "never followed", "notifications/initialized", "DELETE",
        "stateless", "matched by JSON-RPC id", "nextCursor", "20 pages", "4 s", "1000 tools",
        "{1,64}", "120 seconds", "CAPABILITY_CALL_TIMEOUT", "no per-capability setting", "#5g-background-tasks",
        "1 MiB", "MAX_RESPONSE_BYTES", "cannot be compiled",
    ]);
    assert_const(const_number("crates/broker/src/dynamic.rs", "DYNAMIC_READ_TIMEOUT"), 60, "DYNAMIC_READ_TIMEOUT (s)", hint);
    assert_mentions(hint, &guide, &["each request has a 125 s deadline", "DYNAMIC_READ_TIMEOUT", "sends nothing for 60 s"]);
}

#[test]
fn the_identity_token_section_has_the_wire_table_vector_and_trust_note() {
    let guide = read_norm(GUIDE);
    assert_mentions("docs/capability-author-guide.md section 5b", &guide, &[
        "### Identity token claims on the wire",
        "### Pinned test vector",
        "\"alg\":\"EdDSA\"",
        "no `iat`, `nbf` or `jti`",
        "Rust field name",
        "never trust it in a real deployment",
        "only from the broker's `/keys`",
        "risk 212",
        "spoof the broker",
    ]);
    assert_absent("guide", &guide, &["Claims you get: `principal`"]);
    // The broker unit tests check the table and the vector against the code; make sure they still exist.
    let token = read_raw("crates/broker/src/token.rs");
    assert!(token.contains("fn the_guides_claim_table_lists_exactly_the_serialized_identity_claims"));
    assert!(token.contains("fn the_guides_pinned_vector_verifies_and_is_reproducible"));
}

#[test]
fn limits_of_the_contract_are_documented() {
    let guide = read_norm(GUIDE);
    let start = guide.find("## 5j. What KubeClaw does not do for you").expect("update docs/capability-author-guide.md: section 5j is gone");
    let section = &guide[start..guide.find("## 6. What to expect").unwrap()];
    assert_mentions("docs/capability-author-guide.md section 5j", section, &[
        "per capability or per tool", "`capability:<name>`", "`capability:<name>/<tool>`",
        "no user claims", "different users", "refuse at call time",
        "always shared", "Per-user credentials are the exception", "`user_credentials`",
        "Principal-lifecycle events are opt-in and not retroactive", "retention policy", "next turn is refused",
    ]);
    assert_absent("docs/capability-author-guide.md section 5j", section, &["no principal-lifecycle signal"]);
    assert_mentions("docs/capability-author-guide.md section 5j (lifecycle)", section, &["not retroactive", "#5m-principal-lifecycle-hooks"]);
    let install = read_norm("docs/INSTALL.md");
    assert_absent("docs/INSTALL.md (erase)", &install, &["No registered capability is told"]);
    assert_mentions("docs/INSTALL.md (erase and registry sections)", &install, &[
        "A capability that declares the principal-lifecycle hooks is told that a user was disabled or erased", "events are not retroactive", "section 5m", "section 5j", "`image` is a provenance field",
    ]);
    // Per-tool authorization really is per capability in the code the guide describes.
    // authorize_capability and the task-event worker both reach this one chokepoint (whitespace-normalised); `agent_run` is lineage only (subagents Q20).
    let tools = read_norm("crates/coordinator/src/turn/tools.rs");
    assert!(tools.contains("authorize_resource( policy, principal, channel_instance, format!(\"capability:{capability}\"), None, agent_run, )"), "authorization resource changed: update guide 5j");
}

#[test]
fn health_probe_and_credential_notes_are_documented() {
    let guide = read_norm(GUIDE);
    assert_mentions("docs/capability-author-guide.md (health probes, third-party credentials)", &guide, &[
        "off your backend", "static or cached copy", "flaps",
        "Wire-protocol backends are outside this path", "own Secret", "neither stamps nor audits",
        "provenance field only", "risk 211",
        "a paginated `tools/list`", "a partial listing counts as healthy", "`GET` and `DELETE` are 405",
    ]);
}

#[test]
fn the_server_guide_exists_and_its_hook_table_matches_the_code() {
    let server = read_norm(SERVER);
    assert_mentions(SERVER, &server, &[
        "Writing a capability", "## 6. Hooks",
        "kubeclaw/on_attachment", "kubeclaw/on_turn_pre", "kubeclaw/on_turn_post",
        "\"attachments\"", "mimeType", "fail closed", "fail open",
        "10 s budget", "MAX_INLINE_CONTENT_BYTES", "8 MiB",
        "5i-what-the-coordinator-sends-you", "reference/capability-echo", "manifest-capability.schema.json",
        "notifications/initialized", "\"tools/call\"",
    ]);
    assert_const(const_number("crates/store/src/hook_config.rs", "DEFAULT_BUDGET_SECS"), 10, "DEFAULT_BUDGET_SECS (s)", "docs/capability-server-guide.md section 6");
    assert!(const_decl(HOOKS, "MAX_INLINE_CONTENT_BYTES").contains("8 * 1024 * 1024"), "inline ceiling changed: update server guide section 6");
    let hooks = read_raw(HOOKS);
    assert!(hooks.contains("fn row_policy"), "hook failure policy moved: re-check server guide section 6");
    for name in ["kubeclaw/on_attachment", "kubeclaw/on_turn_pre", "kubeclaw/on_turn_post"] {
        assert!(hooks.contains(name), "{name} missing from hooks.rs: update server guide section 6");
    }
    let turn = read_raw("crates/coordinator/src/turn/mod.rs");
    assert!(turn.contains("\"attachments\""), "attachment hook payload shape changed: update server guide section 6");
    assert_mentions("author guide", &read_norm(GUIDE), &["docs/capability-server-guide.md"]);
    assert_mentions("docs/tool-author-guide.md", &read_norm("docs/tool-author-guide.md"), &["docs/capability-server-guide.md"]);
    assert_mentions("docs/INSTALL.md", &read_norm("docs/INSTALL.md"), &["docs/capability-server-guide.md"]);
}

#[test]
fn the_contradictions_in_114_are_fixed() {
    let guide = read_norm(GUIDE);
    assert_absent("guide", &guide, &["(Calling them is cycle 2.)"]);

    let arch = read_norm("docs/specs/2026-09-12-v2-architecture-design.md");
    assert_mentions("docs/specs/2026-09-12-v2-architecture-design.md", &arch, &[
        "broker (see the note below)", "(#114)", "OWN storage",
        "+ uses, identity_claims, workload", "never verified against a running pod",
    ]);
    // The schema really carries what the amended note lists.
    let schema = read_raw("crates/proto/schemas/manifest-capability.schema.json");
    for key in ["\"uses\"", "\"identity_claims\"", "\"workload\""] {
        assert!(schema.contains(key), "schema lost {key}: update the architecture spec 6.4 amendment");
    }

    let m2b = read_norm("docs/specs/2026-09-14-v2-m2b-capabilities.md");
    assert_mentions("docs/specs/2026-09-14-v2-m2b-capabilities.md", &m2b, &[
        "no RAG or transcription capability image ships here", "Amended 2026-10-16 (#114)", "reference capability images",
    ]);
    for dir in ["capability-echo", "capability-external", "capability-summarise"] {
        assert!(repo_root().join("reference").join(dir).is_dir(), "reference/{dir} is gone: update the M2b amendment");
    }

    let tool = read_norm("docs/tool-author-guide.md");
    assert_absent("tool guide", &tool, &["`http://broker:8443/s/<uuid>`", "pointing at `http://broker:8443"]);
    assert_mentions("docs/tool-author-guide.md", &tool, &["<broker origin>/s/<uuid>"]);
}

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

#[test]
fn the_probe_can_see_a_stale_string_and_a_missing_one() {
    // Positive control for every absence/presence assertion below.
    let doc = "Calling them is `cycle 2`.";
    assert!(std::panic::catch_unwind(|| assert_absent("doc", doc, &["calling them is cycle 2"])).is_err());
    assert!(std::panic::catch_unwind(|| assert_mentions("doc", doc, &["no such text"])).is_err());
    assert_eq!(const_number(MCP, "MAX_RESPONSE_BYTES"), 1024, "first number of `1024 * 1024`");
}

#[test]
fn the_coordinator_client_section_states_the_values_the_code_uses() {
    let guide = read_norm(GUIDE);
    assert_mentions("guide", &guide, &["## 5i. What the coordinator sends you"]);
    let section = &guide[guide.find("## 5i. What the coordinator sends you").unwrap()..];
    let section = &section[..section.find("## 5j.").expect("5j follows 5i")];

    // Values read from the code, then required in the guide.
    let version = const_decl(MCP, "MCP_PROTOCOL_VERSION");
    assert!(version.contains("\"2025-06-18\""), "code changed the protocol version: {version}");
    assert_eq!(const_number(CAP_MOD, "CAPABILITY_CALL_TIMEOUT") , 30, "from_secs(30)");
    assert_eq!(const_number(MCP, "MAX_LIST_PAGES"), 20);
    assert_eq!(const_number(MCP, "LIST_TOOLS_DEADLINE"), 4);
    assert_eq!(const_number(MCP, "MAX_TOOLS_PER_CAPABILITY"), 1000);
    assert_eq!(const_number(MCP, "CANCEL_NOTIFY_TIMEOUT"), 2);
    assert!(const_decl(MCP, "MAX_RESPONSE_BYTES").contains("1024 * 1024"), "the cap is no longer 1 MiB");
    assert!(read_raw("crates/coordinator/src/turn/tools.rs").contains("^[a-zA-Z0-9_-]{{1,64}}$"));

    assert_mentions("guide 5i", section, &[
        "`protocolVersion` `2025-06-18` and discards your answer",
        "`Accept: application/json, text/event-stream`",
        "Redirects are never followed",
        "`initialize`, then `notifications/initialized`, then exactly one request, then a best-effort `DELETE`",
        "(2 s timeout, answer ignored",
        "your capability must be stateless across calls",
        "Responses are matched by JSON-RPC id",
        "skips server notifications, server requests and events with empty data",
        "Ids `7`, `7.0` and `\"7\"` count as equal",
        "follows `nextCursor` for up to 20 pages",
        "within 4 s of the start of the listing",
        "At most 1000 tools per capability",
        "`^[a-zA-Z0-9_-]{1,64}$`",
        "is skipped with a warning",
        "30 seconds per request, body included",
        "`CAPABILITY_CALL_TIMEOUT`",
        "There is no per-capability setting",
        "[section 5g](#5g-background-tasks)",
        "1 MiB per response",
        "`MAX_RESPONSE_BYTES`",
        "Truncate or page your own output",
    ]);
}

#[test]
fn the_identity_token_section_has_the_wire_table_vector_and_trust_note() {
    let guide = read_norm(GUIDE);
    assert_mentions("guide", &guide, &[
        "### Identity token claims on the wire",
        "### Pinned test vector",
        "{\"typ\":\"JWT\",\"alg\":\"EdDSA\",\"kid\":\"<kid>\"}",
        "There is no `iat`, `nbf` or `jti`",
        "`principal` is the Rust field name on `IdentityClaims` after verification; it is not a claim on the wire",
        "The charged principal's UUID",
        "the integrity of the key set rests on the network",
        "PROJECT-STATE risk 212",
        "Anyone who can spoof the broker Service can hand you keys of their own",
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
    let start = guide.find("## 5j. What KubeClaw does not do for you").expect("5j exists");
    let section = &guide[start..guide.find("## 6. What to expect").unwrap()];
    assert_mentions("guide 5j", section, &[
        "**Authorization is per capability, not per tool.**",
        "`capability:<name>`",
        "register separate capabilities",
        "decide inside your capability from the identity token",
        "**Tool listing carries no user claims.**",
        "You cannot show different tools to different users",
        "refuse at call time",
        "**Capability credentials are always shared.**",
        "held by `svc:<capability>`",
        "recorded non-goal",
        "`docs/specs/2026-10-10-v2-secret-backends.md` section 1.2",
        "`user_services`",
        "**There is no principal-lifecycle signal.**",
        "own retention policy",
    ]);
    // The spec the credentials note cites really says it.
    let spec = read_norm("docs/specs/2026-10-10-v2-secret-backends.md");
    assert_mentions("secret-backends spec", &spec, &["per-user credentials for capabilities"]);
    let install = read_norm("docs/INSTALL.md");
    assert_mentions("INSTALL", &install, &[
        "The erase reaches KubeClaw's own data only",
        "No registered capability is told that a user was disabled or erased",
        "section 5j",
        "A capability manifest's `image` is a provenance field",
    ]);
    // Per-tool authorization really is per capability in the code the guide describes.
    let tools = read_raw("crates/coordinator/src/turn/tools.rs");
    assert!(tools.contains("format!(\"capability:{capability_name}\")"));
}

#[test]
fn health_probe_and_credential_notes_are_documented() {
    let guide = read_norm(GUIDE);
    assert_mentions("guide", &guide, &[
        "**Keep `initialize` and `tools/list` off your backend.**",
        "Serve them from a static or cached copy",
        "hide ALL your tools from every turn",
        "**Wire-protocol backends are outside this path.**",
        "keeps that password in its own Secret",
        "The broker neither stamps nor audits those connections",
        "it is a provenance field only",
        "PROJECT-STATE risk 211",
    ]);
}

#[test]
fn the_server_guide_exists_and_its_hook_table_matches_the_code() {
    let server = read_norm("docs/capability-server-guide.md");
    assert_mentions("server guide", &server, &[
        "# Writing a capability (the server side)",
        "This is a separate file because",
        "## 6. Hooks",
        "`kubeclaw/on_attachment`", "`kubeclaw/on_turn_pre`", "`kubeclaw/on_turn_post`",
        "{\"attachments\": [{\"type\": \"image\" or \"audio\", \"data\": \"<base64>\", \"mimeType\": \"<mime>\"}]}",
        "fail closed: the turn fails",
        "fail open: the turn continues without it",
        "under one 10 s budget for the phase",
        "(`MAX_INLINE_CONTENT_BYTES`)",
        "at most 8 MiB",
        "capability-author-guide.md#5i-what-the-coordinator-sends-you",
        "reference/capability-echo",
        "crates/proto/schemas/manifest-capability.schema.json",
    ]);
    assert_eq!(const_number(HOOKS, "HOOK_PHASE_BUDGET"), 10);
    assert!(const_decl(HOOKS, "MAX_INLINE_CONTENT_BYTES").contains("8 * 1024 * 1024"));
    let hooks = read_raw(HOOKS);
    assert!(hooks.contains("HookKind::OnAttachment)"), "on_attachment is the one fail-closed kind");
    for name in ["kubeclaw/on_attachment", "kubeclaw/on_turn_pre", "kubeclaw/on_turn_post"] {
        assert!(hooks.contains(name), "{name} missing from hooks.rs");
    }
    let turn = read_raw("crates/coordinator/src/turn/mod.rs");
    assert!(turn.contains("\"attachments\": blocks"), "attachment hook payload shape changed");
    // The author guide points readers at the new file.
    assert_mentions("guide", &read_norm(GUIDE), &["`docs/capability-server-guide.md`"]);
}

#[test]
fn the_contradictions_in_114_are_fixed() {
    let guide = read_norm(GUIDE);
    assert_absent("guide", &guide, &["(Calling them is cycle 2.)"]);
    assert_mentions("guide", &guide, &["Section 5a describes the call path."]);

    let arch = read_norm("docs/specs/2026-09-12-v2-architecture-design.md");
    assert_mentions("architecture spec", &arch, &[
        "broker (see the note below)",
        "Note (2026-10-16, #114): the T2 egress cell is the in-cluster default",
        "also needs egress to its OWN storage",
        "(+ uses, identity_claims, workload: see the Amended note below)",
        "**Amended 2026-10-16 (#114):**",
        "`crates/proto/schemas/manifest-capability.schema.json`, which also carries `uses`",
        "`identity_claims` and `workload`",
        "stored and logged but never verified against a running pod (PROJECT-STATE risk 211)",
    ]);
    // The schema really carries what the amended note lists.
    let schema = read_raw("crates/proto/schemas/manifest-capability.schema.json");
    for key in ["\"uses\"", "\"identity_claims\"", "\"workload\""] {
        assert!(schema.contains(key), "schema lost {key}");
    }

    let m2b = read_norm("docs/specs/2026-09-14-v2-m2b-capabilities.md");
    assert_mentions("M2b spec", &m2b, &[
        "no RAG or transcription capability image ships here",
        "**Amended 2026-10-16 (#114):** this paragraph describes M2b as delivered and is kept as written",
        "three reference capability images under `reference/`",
    ]);
    for dir in ["capability-echo", "capability-external", "capability-summarise"] {
        assert!(repo_root().join("reference").join(dir).is_dir(), "reference/{dir} is gone");
    }

    let tool = read_norm("docs/tool-author-guide.md");
    assert_absent("tool guide", &tool, &["`http://broker:8443/s/<uuid>`", "pointing at `http://broker:8443"]);
    assert_mentions("tool guide", &tool, &["`<broker origin>/s/<uuid>`", "not a fixed `http://broker:8443`"]);
}

//! Derived documentation checks (docs/specs/2026-11-29-v2-ci-and-doc-tests.md D3b, docs/DOC-TESTS.md): facts that come from
//! code are read from code, not typed into a test.
//!
//! * CLI: every `kubeclaw-admin` subcommand path, found by walking `--help` of the built binary, is written in docs/INSTALL.md.
//! * Manifest schemas: every property of each manifest schema in crates/proto/schemas, at any depth (through `properties`,
//!   array `items`, `oneOf`/`anyOf`/`allOf` branches, `additionalProperties` maps and local `$ref`s; path notation in `walk`:
//!   `parent.child`, items and branches transparent, a map's free key is `*`), is mentioned in backticks in the author
//!   document of that manifest.
//!
//! Gaps that exist today are listed in `KNOWN_UNDOCUMENTED_*`. The lists may only shrink: an entry that is now documented, or
//! that names something that no longer exists, fails, so the list is deleted from as the documentation is written. A new gap
//! (a new subcommand, a new field) fails until it is documented. No database, no docker, no network.
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::Command;

const INSTALL: &str = include_str!("../../../docs/INSTALL.md");
const CAPABILITY_AUTHOR: &str = include_str!("../../../docs/capability-author-guide.md");
const CAPABILITY_SERVER: &str = include_str!("../../../docs/capability-server-guide.md");
const CHANNEL_ADAPTER: &str = include_str!("../../../docs/channel-adapter-guide.md");
const TOOL_AUTHOR: &str = include_str!("../../../docs/tool-author-guide.md");

// ---------- the operator CLI ----------

/// Subcommand paths of `kubeclaw-admin` that docs/INSTALL.md does not write today. May only shrink.
const KNOWN_UNDOCUMENTED_CLI: &[&str] = &[
    "agent-profile delete",
    "agent-profile get",
    "agent-profile list",
    "approval get",
    "approval list",
    "binding delete",
    "binding get",
    "binding list",
    "channel-instance delete",
    "channel-instance get",
    "channel-instance list",
    "conversation get",
    "group",
    "group add-member",
    "group create",
    "group delete",
    "group get",
    "group list",
    "group members",
    "group remove-member",
    "identity get",
    "login-oidc",
    "quota delete",
    "quota get",
    "quota list",
    "registry delete",
    "role delete",
    "role list",
    "sandbox delete",
    "sandbox get",
    "sandbox list",
    "sandbox put",
    "service disable",
    "service reject",
    "tool-output-rule delete",
    "tool-output-rule get",
    "tool-output-rule ls",
    "turn get",
    "unlink-identity",
    "user get",
    "user set-password",
    "volume delete",
    "volume get",
    "volume list",
    "whoami",
];

/// Fewer than this many subcommand paths means the help walk stopped finding them (129 on 2026-11-29).
const CLI_PATH_FLOOR: usize = 120;

/// `kubeclaw-admin <path> --help`. The child's environment pins clap's output (no colour, no terminal-width wrapping that
/// depends on the caller's terminal), so the parse below sees the same text on every host.
fn admin_help(path: &[String]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_kubeclaw-admin"))
        .args(path)
        .arg("--help")
        .env("NO_COLOR", "1")
        .env("CLICOLOR", "0")
        .env_remove("CLICOLOR_FORCE")
        .env("COLUMNS", "100")
        .env("TERM", "dumb")
        .output()
        .unwrap_or_else(|e| panic!("running kubeclaw-admin {} --help: {e}", path.join(" ")));
    assert!(
        out.status.success(),
        "kubeclaw-admin {} --help exited with {:?}: {}",
        path.join(" "),
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("help is UTF-8")
}

/// The names in the `Commands:` section of clap help (`help` excluded), in order. A name line is indented by exactly two
/// spaces; deeper-indented lines are wrapped descriptions. The section ends at the first blank line.
fn commands_of(help: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut inside = false;
    for line in help.lines() {
        if line.trim_end() == "Commands:" {
            inside = true;
        } else if inside {
            if line.trim().is_empty() {
                break;
            }
            if line.starts_with("  ") && !line.starts_with("   ") {
                let name = line.split_whitespace().next().unwrap();
                if name != "help" {
                    out.push(name.to_string());
                }
            }
        }
    }
    out
}

/// Global options of the top-level help that take a value (`--url <URL>`), without the dashes.
fn value_flags(help: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut inside = false;
    for line in help.lines() {
        if line.trim_end() == "Options:" {
            inside = true;
        } else if inside && line.trim().is_empty() {
            break;
        } else if inside {
            for tok in line.split_whitespace().take(3) {
                if let Some(f) = tok.strip_prefix("--") {
                    let f = f.trim_end_matches(',');
                    if line.contains(&format!("--{f} <")) {
                        out.insert(f.to_string());
                    }
                }
            }
        }
    }
    out
}

/// Every full subcommand path (`["user", "erase"]`), found by walking `--help` recursively.
fn cli_paths() -> (Vec<Vec<String>>, BTreeSet<String>) {
    let top = admin_help(&[]);
    let flags = value_flags(&top);
    let mut paths = Vec::new();
    let mut queue: Vec<Vec<String>> = commands_of(&top).into_iter().map(|c| vec![c]).collect();
    assert!(!queue.is_empty(), "no subcommands parsed from `kubeclaw-admin --help`; the help format changed? Output:\n{top}");
    while let Some(p) = queue.pop() {
        let help = admin_help(&p);
        for c in commands_of(&help) {
            let mut q = p.clone();
            q.push(c);
            queue.push(q);
        }
        paths.push(p);
    }
    paths.sort();
    (paths, flags)
}

/// Whether `doc` writes `kubeclaw-admin <path...>` as a command. Rule: after an occurrence of `kubeclaw-admin`, skip global
/// flags (`--url X`, `--ca-file X`, `--limit N`: the options `kubeclaw-admin --help` lists with a value; `--flag=value`; any other `--flag` is skipped alone), then the next
/// words, with surrounding punctuation (backticks, quotes, commas, periods, parentheses) removed, must be the path words in
/// order. A longer command that starts with the path counts (`users list` documents `users`).
fn documented(doc: &str, path: &[String], value_flags: &BTreeSet<String>) -> bool {
    let clean = |w: &str| {
        w.trim_matches(|c: char| "`'\",.;:()[]*".contains(c))
            .to_string()
    };
    for at in doc.match_indices("kubeclaw-admin").map(|(i, _)| i) {
        let rest = &doc[at + "kubeclaw-admin".len()..];
        if rest
            .chars()
            .next()
            .is_some_and(|c| c.is_alphanumeric() || c == '-' || c == '_' || c == '.')
        {
            continue; // `kubeclaw-admin-cli` and the like
        }
        let words: Vec<String> = rest.split_whitespace().take(16).map(clean).collect();
        let mut i = 0;
        while i < words.len() && words[i].starts_with('-') {
            let name = words[i].trim_start_matches('-');
            i += if !words[i].contains('=') && value_flags.contains(name) {
                2
            } else {
                1
            };
        }
        if words.len() >= i + path.len()
            && words[i..i + path.len()]
                .iter()
                .zip(path)
                .all(|(a, b)| a == b)
        {
            return true;
        }
    }
    false
}

#[test]
fn the_help_walk_is_not_vacuous() {
    let (paths, flags) = cli_paths();
    let names: Vec<String> = paths.iter().map(|p| p.join(" ")).collect();
    assert!(
        paths.len() >= CLI_PATH_FLOOR,
        "only {} subcommand paths found (floor {CLI_PATH_FLOOR}): {names:?}",
        paths.len()
    );
    assert!(
        paths.iter().any(|p| p.len() >= 2),
        "the walk never recursed into a subcommand: {names:?}"
    );
    assert!(
        flags.contains("url"),
        "the global value flags were not parsed from `Options:`: {flags:?}"
    );
}

#[test]
fn the_documented_form_rule_accepts_and_refuses_what_it_should() {
    let flags: BTreeSet<String> = ["url".to_string()].into();
    let p = |s: &str| s.split(' ').map(str::to_string).collect::<Vec<_>>();
    let doc = "Run `kubeclaw-admin user disable 'x'` or kubeclaw-admin --url http://a:1 secret set --name n. Then kubeclaw-admin users.";
    assert!(documented(doc, &p("user disable"), &flags));
    assert!(
        documented(doc, &p("secret set"), &flags),
        "a global flag with a value is skipped"
    );
    assert!(
        documented(doc, &p("secret"), &flags),
        "a prefix of a documented command is documented"
    );
    assert!(documented(doc, &p("users"), &flags));
    assert!(
        !documented(doc, &p("user erase"), &flags),
        "a sibling path is not documented by another"
    );
    assert!(
        !documented(doc, &p("disable"), &flags),
        "the words must follow kubeclaw-admin directly"
    );
    assert!(!documented(
        "see kubeclaw-admin-cli user erase",
        &p("user erase"),
        &flags
    ));
}

#[test]
fn every_kubeclaw_admin_subcommand_path_is_documented_in_install() {
    let (paths, flags) = cli_paths();
    let all: BTreeSet<String> = paths.iter().map(|p| p.join(" ")).collect();
    let undocumented: BTreeSet<String> = paths
        .iter()
        .filter(|p| !documented(INSTALL, p, &flags))
        .map(|p| p.join(" "))
        .collect();
    let known: BTreeSet<String> = KNOWN_UNDOCUMENTED_CLI
        .iter()
        .map(|s| s.to_string())
        .collect();
    let new_gaps: Vec<&String> = undocumented.difference(&known).collect();
    assert!(
        new_gaps.is_empty(),
        "docs/INSTALL.md does not write these `kubeclaw-admin` commands (as `kubeclaw-admin <path>`): {new_gaps:?}. Document them; do not add them to KNOWN_UNDOCUMENTED_CLI"
    );
    let now_documented: Vec<&String> = known
        .difference(&undocumented)
        .filter(|k| all.contains(*k))
        .collect();
    assert!(
        now_documented.is_empty(),
        "now documented: remove from KNOWN_UNDOCUMENTED_CLI: {now_documented:?}"
    );
    let gone: Vec<&String> = known.iter().filter(|k| !all.contains(*k)).collect();
    assert!(
        gone.is_empty(),
        "KNOWN_UNDOCUMENTED_CLI names commands that no longer exist: {gone:?}"
    );
}

// ---------- manifest schemas ----------

/// `(schema, field)` pairs (field a dotted path, notation in `walk`) that the author document does not mention in backticks
/// today. May only shrink.
const KNOWN_UNDOCUMENTED_MANIFEST_FIELDS: &[(&str, &str)] = &[
    (
        "manifest-channel-instance.schema.json",
        "verification_credential",
    ),
    (
        "manifest-channel-instance.schema.json",
        "verification_namespace",
    ),
    ("manifest-channel.schema.json", "verification_config"),
    (
        "manifest-channel.schema.json",
        "verification_config.basestring_template",
    ),
    (
        "manifest-channel.schema.json",
        "verification_config.conversation_pointer",
    ),
    ("manifest-channel.schema.json", "verification_config.guards"),
    (
        "manifest-channel.schema.json",
        "verification_config.guards.require_absent",
    ),
    (
        "manifest-channel.schema.json",
        "verification_config.guards.require_equals",
    ),
    (
        "manifest-channel.schema.json",
        "verification_config.guards.require_equals.pointer",
    ),
    (
        "manifest-channel.schema.json",
        "verification_config.guards.require_equals.value",
    ),
    (
        "manifest-channel.schema.json",
        "verification_config.guards.require_present",
    ),
    (
        "manifest-channel.schema.json",
        "verification_config.identity",
    ),
    (
        "manifest-channel.schema.json",
        "verification_config.identity.namespace_pointer",
    ),
    (
        "manifest-channel.schema.json",
        "verification_config.identity.subject_pointer",
    ),
    (
        "manifest-channel.schema.json",
        "verification_config.max_skew_secs",
    ),
    (
        "manifest-channel.schema.json",
        "verification_config.signature_header",
    ),
    (
        "manifest-channel.schema.json",
        "verification_config.signature_prefix",
    ),
    (
        "manifest-channel.schema.json",
        "verification_config.text_pointer",
    ),
    (
        "manifest-channel.schema.json",
        "verification_config.thread_pointer",
    ),
    (
        "manifest-channel.schema.json",
        "verification_config.timestamp_header",
    ),
    ("manifest-sandbox.schema.json", "run_as.gid"),
    (
        "manifest-tool.schema.json",
        "identity_claims.conversation_kind",
    ),
    ("manifest-tool.schema.json", "identity_claims.email"),
    ("manifest-tool.schema.json", "identity_claims.groups"),
    (
        "manifest-tool.schema.json",
        "identity_claims.groups.prefixes",
    ),
    (
        "manifest-tool.schema.json",
        "identity_claims.groups.sources",
    ),
    ("manifest-tool.schema.json", "identity_claims.username"),
    ("manifest-tool.schema.json", "run_as.gid"),
];

/// Manifest schema file -> the documents that must mention its fields (any one of them). A file in the schema directory whose
/// name contains `manifest` must be listed here, so a new manifest cannot be forgotten.
fn manifest_docs() -> Vec<(&'static str, Vec<(&'static str, &'static str)>)> {
    vec![
        (
            "manifest-capability.schema.json",
            vec![
                ("capability-author-guide.md", CAPABILITY_AUTHOR),
                ("capability-server-guide.md", CAPABILITY_SERVER),
            ],
        ),
        (
            "manifest-channel.schema.json",
            vec![
                ("channel-adapter-guide.md", CHANNEL_ADAPTER),
                ("INSTALL.md", INSTALL),
            ],
        ),
        // The channel instance document (`kubeclaw-admin channel-instance put`) is the operator's half of a channel manifest.
        (
            "manifest-channel-instance.schema.json",
            vec![
                ("channel-adapter-guide.md", CHANNEL_ADAPTER),
                ("INSTALL.md", INSTALL),
            ],
        ),
        (
            "manifest-tool.schema.json",
            vec![
                ("tool-author-guide.md", TOOL_AUTHOR),
                ("INSTALL.md", INSTALL),
            ],
        ),
        (
            "manifest-sandbox.schema.json",
            vec![
                ("tool-author-guide.md", TOOL_AUTHOR),
                ("INSTALL.md", INSTALL),
            ],
        ),
    ]
}

fn schema_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../proto/schemas")
}

/// Every property name of a manifest schema, as a dotted path (see `walk`).
fn fields_of(schema_file: &str) -> Vec<String> {
    let text = std::fs::read_to_string(schema_dir().join(schema_file))
        .unwrap_or_else(|e| panic!("reading {schema_file}: {e}"));
    let v: serde_json::Value =
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("{schema_file} is not JSON: {e}"));
    assert!(
        v.get("properties").and_then(|p| p.as_object()).is_some(),
        "{schema_file} has no top-level properties"
    );
    fields_of_value(&v, schema_file)
}

/// The dotted property paths of a schema value, sorted and de-duplicated.
fn fields_of_value(root: &serde_json::Value, what: &str) -> Vec<String> {
    let mut out = BTreeSet::new();
    walk(root, root, &[], &mut out, what, 0);
    out.into_iter().collect()
}

/// Path notation (the names in KNOWN_UNDOCUMENTED_MANIFEST_FIELDS): property names joined by `.`. Array `items` (and
/// tuple items), `oneOf` / `anyOf` / `allOf` branches are transparent: `volumes.items.properties.class` is `volumes.class`,
/// `identity_claims.groups.oneOf[1].properties.prefixes` is `identity_claims.groups.prefixes`. An `additionalProperties`
/// object schema (a map whose keys are free) is the segment `*`: `hook_config.additionalProperties.properties.budget_secs`
/// is `hook_config.*.budget_secs`. A local `$ref` (`#/definitions/..`, `#/$defs/..`) is followed. `if` / `then` / `else`
/// are not walked (they constrain properties declared elsewhere).
fn walk(
    root: &serde_json::Value,
    v: &serde_json::Value,
    prefix: &[String],
    out: &mut BTreeSet<String>,
    what: &str,
    depth: usize,
) {
    assert!(
        depth < 64,
        "{what}: schema nesting deeper than 64 at {prefix:?} (a $ref cycle?)"
    );
    let Some(obj) = v.as_object() else { return };
    if let Some(r) = obj.get("$ref").and_then(|r| r.as_str()) {
        let target = r
            .strip_prefix('#')
            .and_then(|p| root.pointer(p))
            .unwrap_or_else(|| {
                panic!("{what}: $ref {r:?} at {prefix:?} is not a local reference that resolves")
            });
        walk(root, target, prefix, out, what, depth + 1);
    }
    if let Some(props) = obj.get("properties").and_then(|p| p.as_object()) {
        for (name, sub) in props {
            let mut path = prefix.to_vec();
            path.push(name.clone());
            out.insert(path.join("."));
            walk(root, sub, &path, out, what, depth + 1);
        }
    }
    match obj.get("items") {
        Some(serde_json::Value::Array(items)) => {
            for i in items {
                walk(root, i, prefix, out, what, depth + 1);
            }
        }
        Some(i) => walk(root, i, prefix, out, what, depth + 1),
        None => {}
    }
    for key in ["oneOf", "anyOf", "allOf"] {
        if let Some(branches) = obj.get(key).and_then(|b| b.as_array()) {
            for b in branches {
                walk(root, b, prefix, out, what, depth + 1);
            }
        }
    }
    if let Some(ap) = obj.get("additionalProperties").filter(|a| a.is_object()) {
        let mut path = prefix.to_vec();
        path.push("*".to_string());
        walk(root, ap, &path, out, what, depth + 1);
    }
}

#[test]
fn the_schema_walk_follows_items_branches_maps_and_refs() {
    let schema: serde_json::Value = serde_json::from_str(
        r##"{
          "properties": {
            "volumes": { "type": "array", "items": { "properties": { "class": {}, "path": {} } } },
            "groups": { "oneOf": [ { "type": "boolean" }, { "properties": { "prefixes": {} } } ] },
            "both": { "anyOf": [ { "properties": { "a": {} } } ], "allOf": [ { "properties": { "b": {} } } ] },
            "hooks": { "additionalProperties": { "properties": { "budget_secs": {} } } },
            "names": { "additionalProperties": { "type": "string" } },
            "closed": { "additionalProperties": false, "properties": { "x": {} } },
            "tuple": { "items": [ { "properties": { "first": {} } } ] },
            "viaref": { "$ref": "#/$defs/thing" },
            "viadef": { "$ref": "#/definitions/other" }
          },
          "$defs": { "thing": { "properties": { "inner": { "properties": { "deep": {} } } } } },
          "definitions": { "other": { "properties": { "o": {} } } }
        }"##,
    )
    .unwrap();
    let got = fields_of_value(&schema, "test schema");
    let want = [
        "both",
        "both.a",
        "both.b",
        "closed",
        "closed.x",
        "groups",
        "groups.prefixes",
        "hooks",
        "hooks.*.budget_secs",
        "names",
        "tuple",
        "tuple.first",
        "viadef",
        "viadef.o",
        "viaref",
        "viaref.inner",
        "viaref.inner.deep",
        "volumes",
        "volumes.class",
        "volumes.path",
    ];
    assert_eq!(got, want);
}

/// Whether `doc` mentions `field` in backticks. A name is mentioned as `` `name` `` or when a longer backticked expression
/// starts with it (`` `tools.allow` ``, `` `uses: {..}` ``, `` `upstream.credential` ``): the character after the name must not
/// continue an identifier. A nested `parent.child` is mentioned as that dotted name, or as `child` in backticks when the
/// document also mentions `parent` in backticks (the guides often list nested keys in a table under their parent).
fn mentioned(doc: &str, field: &str) -> bool {
    let plain = |name: &str| {
        let pat = format!("`{name}");
        doc.match_indices(&pat).any(|(i, _)| {
            !doc[i + pat.len()..]
                .chars()
                .next()
                .is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '-')
        })
    };
    match field.split_once('.') {
        None => plain(field),
        Some((parent, _)) => {
            let child = field.rsplit('.').next().unwrap();
            plain(field) || (plain(parent) && plain(child))
        }
    }
}

#[test]
fn the_mentioned_rule_accepts_and_refuses_what_it_should() {
    let doc = "| `tools` | .. | and `tools.allow` and `uses: {llm}` and `output` with `thinking_max` and `thinking_maximum`";
    assert!(mentioned(doc, "tools") && mentioned(doc, "tools.allow") && mentioned(doc, "uses"));
    assert!(
        !mentioned(doc, "tool"),
        "a longer identifier does not mention a shorter one"
    );
    assert!(
        mentioned(doc, "output.thinking_max"),
        "child under a documented parent"
    );
    assert!(!mentioned(doc, "output.thinking_min"));
    assert!(!mentioned("thinking_max without backticks", "thinking_max"));
}

#[test]
fn every_manifest_schema_is_mapped_and_yields_properties() {
    let map = manifest_docs();
    let mut seen = BTreeSet::new();
    for e in std::fs::read_dir(schema_dir()).expect("crates/proto/schemas exists") {
        let name = e.unwrap().file_name().to_string_lossy().into_owned();
        if name.contains("manifest") {
            assert!(
                map.iter().any(|(s, _)| *s == name),
                "{name} is a manifest schema with no entry in manifest_docs(): map it to the document that must describe its fields"
            );
            seen.insert(name);
        }
    }
    for (schema, _) in &map {
        assert!(
            seen.contains(*schema),
            "manifest_docs() names {schema}, which is not in crates/proto/schemas"
        );
        let n = fields_of(schema).len();
        assert!(n >= 3, "{schema} yielded only {n} properties; the schema layout changed or the walk is vacuous");
    }
    assert!(
        seen.len() >= 5,
        "found only {} manifest schemas: {seen:?}",
        seen.len()
    );
}

#[test]
fn every_manifest_schema_field_is_documented_in_its_author_guide() {
    let mut undocumented: BTreeSet<(String, String)> = BTreeSet::new();
    let mut all: BTreeSet<(String, String)> = BTreeSet::new();
    for (schema, docs) in manifest_docs() {
        for f in fields_of(schema) {
            all.insert((schema.to_string(), f.clone()));
            if !docs.iter().any(|(_, text)| mentioned(text, &f)) {
                undocumented.insert((schema.to_string(), f));
            }
        }
    }
    let known: BTreeSet<(String, String)> = KNOWN_UNDOCUMENTED_MANIFEST_FIELDS
        .iter()
        .map(|(s, f)| (s.to_string(), f.to_string()))
        .collect();
    let new_gaps: Vec<&(String, String)> = undocumented.difference(&known).collect();
    assert!(
        new_gaps.is_empty(),
        "manifest fields with no backticked mention in their guide (schema, field): {new_gaps:?}. Document them; do not add them to KNOWN_UNDOCUMENTED_MANIFEST_FIELDS"
    );
    let now_documented: Vec<&(String, String)> = known
        .difference(&undocumented)
        .filter(|k| all.contains(*k))
        .collect();
    assert!(
        now_documented.is_empty(),
        "now documented: remove from KNOWN_UNDOCUMENTED_MANIFEST_FIELDS: {now_documented:?}"
    );
    let gone: Vec<&(String, String)> = known.iter().filter(|k| !all.contains(*k)).collect();
    assert!(
        gone.is_empty(),
        "KNOWN_UNDOCUMENTED_MANIFEST_FIELDS names fields that no longer exist: {gone:?}"
    );
}

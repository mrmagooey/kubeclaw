//! Docs gate for tool scratch (docs/specs/2026-10-25-v2-tool-scratch.md). No cluster: string presence in the shipped docs,
//! whitespace-normalised and section-scoped, plus the stale claim that must be gone.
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

/// INSTALL's `### Tool Job scratch`, up to the next `## ` or `### ` heading.
fn install_subsection(doc: &str) -> &str {
    let h = "### Tool Job scratch";
    let start = doc.find(h).expect("INSTALL.md: the section \"### Tool Job scratch\" is gone");
    let rest = &doc[start + h.len()..];
    let end = [rest.find(" ## "), rest.find(" ### ")].into_iter().flatten().min().unwrap_or(rest.len());
    &rest[..end]
}

#[test]
fn the_tool_author_guide_documents_scratch_in_sections_1_2_and_7() {
    let doc = read_norm("docs/tool-author-guide.md");
    assert_mentions(
        "tool-author-guide.md (section 1)",
        section("tool-author-guide.md", &doc, "## 1. What a tool is"),
        &[
            "| scratch space | directory `/tmp`, a private disk-backed emptyDir; env `HOME=/tmp` and `TMPDIR=/tmp` | every tool Job |",
            "The root filesystem is read-only; `/tmp` is the only writable path besides `workspace`.",
        ],
    );
    assert_mentions(
        "tool-author-guide.md (section 2)",
        section("tool-author-guide.md", &doc, "## 2. The manifest"),
        &[
            "`scratch_mib`",
            "An integer from 1 to 65536",
            "When absent it is 256",
            "`KUBECLAW_TOOL_SCRATCH_MAX_MIB` (default 2048)",
            "stored as submitted",
            "scratch_mib <n> exceeds the operator ceiling <m>; the tool will get <m> MiB",
            "A ceiling below 256 caps the default too",
            "There is no way to ask for no scratch",
        ],
    );
    assert_mentions(
        "tool-author-guide.md (section 7)",
        section("tool-author-guide.md", &doc, "## 7. Limits and refusals"),
        &[
            "### Scratch space",
            "`HOME` and `TMPDIR` are reserved",
            "10 to 70 seconds after the limit is passed",
            "`tool exited <code>: killed: evicted (<kubelet message>)`",
            "`the tool's pod was lost`",
            "`tool exited 137: ...`",
            "`LocalStorageCapacityIsolationFSQuotaMonitoring`",
            "hides anything the image keeps in `/tmp`",
            "`HOME` overrides the image's own",
            "`sizeLimit` is not a scheduler request",
            "`resources.requests.ephemeral-storage`",
            "The attachments `workspace` is separate and unchanged",
            "`<code>` may be 0 if the tool caught SIGTERM and exited cleanly; the eviction line is authoritative",
        ],
    );
}

#[test]
fn install_documents_the_ceiling_the_node_disk_note_and_the_reserved_names() {
    let doc = read_norm("docs/INSTALL.md");
    assert_mentions(
        "INSTALL.md",
        &doc,
        &[
            "| `KUBECLAW_TOOL_SCRATCH_MAX_MIB` | `2048` | Operator ceiling on a tool Job's writable `/tmp` scratch, `1..=65536` MiB, digits only; anything else aborts startup. | all (parsed in every mode; used only with `kubernetes`) |",
        ],
    );
    let sub = install_subsection(&doc);
    assert_mentions(
        "INSTALL.md (### Tool Job scratch)",
        sub,
        &[
            "does not add an `ephemeral-storage` request",
            "can overcommit a node's disk",
            "`HOME` and `TMPDIR` are reserved",
            "`base_url_envs`",
            "10 to 70 seconds",
        ],
    );
}

#[test]
fn the_changelog_and_project_state_record_scratch() {
    let changelog = read_norm("CHANGELOG.md");
    let start = changelog.find("## [0.1.0]").expect("CHANGELOG.md: [0.1.0] is gone");
    let rest = &changelog[start + 3..];
    let released = &rest[..rest.find(" ## [").map_or(rest.len(), |i| i)];
    assert_mentions(
        "CHANGELOG.md [0.1.0]",
        released,
        &[
            "Tool scratch:",
            "`scratch_mib`",
            "`0054_tool_scratch.sql`",
            "`KUBECLAW_TOOL_SCRATCH_MAX_MIB`",
            "`killed: evicted (<kubelet message>)`",
        ],
    );
    let state = read_norm("docs/PROJECT-STATE.md");
    assert_mentions(
        "PROJECT-STATE.md",
        &state,
        &["Note (tool scratch, 2026-10-25)", "implemented on `feat/tool-scratch`", "docs/specs/2026-10-25-v2-tool-scratch.md"],
    );
}

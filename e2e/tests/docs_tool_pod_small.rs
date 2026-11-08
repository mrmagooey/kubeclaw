//! Docs gate for tool pod small items (docs/specs/2026-10-27-v2-tool-pod-small.md). No cluster: string presence in the shipped
//! docs, whitespace-normalised and section-scoped, plus the stale "item 5" pointers that must be gone.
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
/// A `###` subsection: up to the next `## ` or `### ` heading.
fn subsection<'a>(name: &str, doc: &'a str, heading: &str) -> &'a str {
    let start = doc.find(heading).unwrap_or_else(|| panic!("{name}: the subsection {heading:?} is gone"));
    let rest = &doc[start + heading.len()..];
    let end = [rest.find(" ## "), rest.find(" ### ")].into_iter().flatten().min().unwrap_or(rest.len());
    &rest[..end]
}

#[test]
fn the_tool_author_guide_documents_run_as_and_shm_mib() {
    let doc = read_norm("docs/tool-author-guide.md");
    assert_mentions(
        "tool-author-guide.md (section 1)",
        section("tool-author-guide.md", &doc, "## 1. What a tool is"),
        &[
            "| shared memory | directory `/dev/shm`, a memory-backed emptyDir of `shm_mib` MiB | the manifest declares `shm_mib` |",
            "The Job runs as uid 65532 unless the manifest declares `run_as` (section 2)",
        ],
    );
    let s2 = section("tool-author-guide.md", &doc, "## 2. The manifest");
    assert_mentions(
        "tool-author-guide.md (section 2)",
        s2,
        &[
            "`run_as`, `shm_mib`",
            "### `run_as`",
            "{\"run_as\": {\"uid\": 1000, \"gid\": 1000}}",
            "Both are required and from 1 to 2147483647",
            "uid 0 and gid 0 are refused",
            "`fsGroup` follows the gid",
            "### `shm_mib`",
            "An integer from 1 to 65536",
            "When absent there is no `/dev/shm` volume and you get the runtime's 64 MiB",
            "`KUBECLAW_TOOL_SHM_MAX_MIB` (default 1024)",
            "shm_mib <n> exceeds the operator ceiling <m>; the tool will get <m> MiB",
            "shm_mib is set but resources.limits.memory is not; /dev/shm pages count against the pod's memory and are bounded only by the node",
        ],
    );
    let s7 = section("tool-author-guide.md", &doc, "## 7. Limits and refusals");
    assert_mentions(
        "tool-author-guide.md (section 7)",
        s7,
        &[
            "### Declaring a uid",
            "`runAsUser` overrides the image's `USER`",
            "the kubelet does not chown image layers",
            "files owned by another uid with mode 0700 or 0750",
            "gid 0 (the root group) is refused",
            "rebuild the image with a non-zero gid that group-owns its files",
            "an image that needs root, a port below 1024 or a writable root filesystem fails whatever uid you declare",
            "### Shared memory",
            "counts against your memory limit",
            "size the limit at least the working set plus `shm_mib`",
            "ENOSPC",
            "Chromium",
        ],
    );
    let s10 = section("tool-author-guide.md", &doc, "## 10. Fetching a public https URL (`public` entries)");
    assert_mentions(
        "tool-author-guide.md (section 10)",
        subsection("tool-author-guide.md", s10, "### Known limits: IPv6 and plain HTTP"),
        &[
            "The broker dials IPv4 only",
            "`not_ipv4`",
            "a plain `http://` URL from a tool is not proxied",
            "hangs until the client's connect timeout",
            "an egress profile",
            "weaker posture",
        ],
    );
}

#[test]
fn install_documents_the_shm_ceiling_the_aggregate_bound_and_the_two_limitations() {
    let doc = read_norm("docs/INSTALL.md");
    assert_mentions(
        "INSTALL.md (env table)",
        &doc,
        &["| `KUBECLAW_TOOL_SHM_MAX_MIB` | `1024` | Operator ceiling on a tool Job's memory-backed `/dev/shm`, `1..=65536` MiB, digits only; anything else aborts startup. | all (parsed in every mode; used only with `kubernetes`) |"],
    );
    assert_mentions(
        "INSTALL.md (uid and shm)",
        subsection("INSTALL.md", &doc, "### Tool Job uid and shared memory"),
        &[
            "`run_as: {uid, gid}`",
            "uid 0 and gid 0 are refused",
            "`fsGroup` is set to the gid",
            "no operator restriction on uids",
            "`KUBECLAW_TOOL_SHM_MAX_MIB`",
            "default 1024",
            "memory-backed",
            "The worst case is the ceiling times the number of tool Jobs running at once",
            "`KUBECLAW_BACKGROUND_JOBS_MAX` (default 32)",
            "20 running tasks per user",
            "foreground tool Jobs have no coordinator-wide cap",
            "ResourceQuota",
        ],
    );
    assert_mentions(
        "INSTALL.md (limitations)",
        subsection("INSTALL.md", &doc, "### IPv6 and plain HTTP (not supported)"),
        &[
            "dials IPv4 only",
            "`not_ipv4`",
            "refused as a malformed host",
            "Plain HTTP is not proxied",
            "only `HTTPS_PROXY`",
            "hangs until its own connect timeout",
            "Operating egress profiles",
            "weaker posture",
            "no per-connection audit",
        ],
    );
}

#[test]
fn the_changelog_and_project_state_record_the_work_and_the_two_decisions() {
    let changelog = read_norm("CHANGELOG.md");
    let start = changelog.find("## [0.1.0]").expect("CHANGELOG.md: [0.1.0] is gone");
    let rest = &changelog[start + 3..];
    let released = &rest[..rest.find(" ## [").map_or(rest.len(), |i| i)];
    assert_mentions(
        "CHANGELOG.md [0.1.0]",
        released,
        &[
            "Tool pod small items:",
            "`run_as`",
            "`shm_mib`",
            "`0055_tool_pod_small.sql`",
            "`KUBECLAW_TOOL_SHM_MAX_MIB`",
            "IPv6 and plain-HTTP",
        ],
    );
    let state = read_norm("docs/PROJECT-STATE.md");
    assert_mentions(
        "PROJECT-STATE.md",
        &state,
        &[
            "Note (tool pod small items, 2026-10-27)",
            "merged to `v2` (tool-pod programme item 5 of 5)",
            "docs/specs/2026-10-27-v2-tool-pod-small.md",
            "IPv6 through the broker is not built",
            "plain-HTTP through the broker is not built",
        ],
    );
}

#[test]
fn the_earlier_specs_no_longer_promise_item_5_and_point_at_the_decision() {
    for rel in [
        "docs/specs/2026-10-26-v2-egress-profiles.md",
        "docs/specs/2026-10-25-v2-https-proxy.md",
        "docs/specs/2026-10-26-v2-tcp-entries.md",
        "docs/specs/2026-10-24-v2-public-egress.md",
    ] {
        let doc = read_norm(rel);
        assert!(!doc.contains("(item 5)"), "{rel} still has a dangling \"(item 5)\"");
        assert!(!doc.contains("only if justified"), "{rel} still has the open \"only if justified\"");
        assert!(doc.contains("2026-10-27-v2-tool-pod-small"), "{rel} does not point at the item 5 spec");
    }
}

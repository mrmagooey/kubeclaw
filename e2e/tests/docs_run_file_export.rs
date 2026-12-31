//! Docs gate for run file export (docs/specs/2026-12-30-v2-run-file-export.md, section 13 and the EX requirements): the author guide
//! section `5s` and the replaced "files are dropped" sentences, the tool author guide bullet, INSTALL's `Run file export` section with
//! every variable, default and metric compared with the source, the ADMIN-API routes, the task workspaces amendment, the amended spec
//! text, PROJECT-STATE (status row, "Current numbers", risks 618 to 628), the changelog, the doc test list and the gate lists, and the
//! words and requirement ids the shipped docs avoid. No cluster: string presence in the shipped docs, whitespace-normalised.
mod support_docs;
use support_docs::{
    assert_absent, assert_mentions, assert_table_row, highest_risk, normalise, read_norm, read_raw,
    repo_root, risk_exists,
};

const ADMIN: &str = "docs/ADMIN-API.md";
const GUIDE: &str = "docs/capability-author-guide.md";
const TOOLS: &str = "docs/tool-author-guide.md";
const INSTALL: &str = "docs/INSTALL.md";
const STATE: &str = "docs/PROJECT-STATE.md";
const SPEC: &str = "docs/specs/2026-12-30-v2-run-file-export.md";
const WORKSPACES: &str = "docs/specs/2026-12-23-v2-task-workspaces.md";
const CONFIG: &str = "crates/coordinator/src/export/config.rs";
const METRICS: &str = "crates/coordinator/src/export/metrics.rs";
const SWEEP: &str = "crates/coordinator/src/task/export_sweep.rs";
const WARM_OUT: &str = "crates/coordinator/src/turn/warm_out.rs";
const SANDBOX: &str = "crates/coordinator/src/turn/sandbox.rs";
const ROW_TITLE: &str = "| **Run file export (run file export)** |";
const BULLET: &str = "- **Run file export (";
const GUIDE_SECTION: &str = "## 5s. Files out of runs (`/work/out`)\n";
const INSTALL_SECTION: &str = "## Run file export\n";

/// The words are built from parts so that this file does not hold them as one literal.
fn joined(parts: &[&str]) -> String {
    parts.concat()
}

/// The text after `start` up to the next occurrence of `end` (or the end of the document).
fn between<'a>(doc: &'a str, start: &str, end: &str) -> &'a str {
    let from = doc.find(start).unwrap_or_else(|| panic!("no {start:?}"));
    let rest = &doc[from + start.len()..];
    let to = rest.find(end).unwrap_or(rest.len());
    &rest[..to]
}

/// The value of the string constant `name` in `src`, with Rust's line continuations applied.
fn rust_string_const(src: &str, name: &str) -> String {
    let at = src
        .find(&format!("const {name}: &str ="))
        .unwrap_or_else(|| panic!("no constant {name}"));
    let tail = &src[at..];
    let open = tail.find('"').expect("open quote") + 1;
    let close = open + tail[open..].find("\";").expect("closing quote");
    let mut out = String::new();
    let mut lines = tail[open..close].split('\n').peekable();
    while let Some(line) = lines.next() {
        match line.strip_suffix('\\') {
            Some(head) if lines.peek().is_some() => {
                out.push_str(head);
                let next = lines.next().expect("next line").trim_start();
                // the continuation line may itself continue
                let mut cur = next.to_string();
                while let Some(h) = cur.strip_suffix('\\').map(str::to_string) {
                    out.push_str(&h);
                    cur = lines.next().unwrap_or_default().trim_start().to_string();
                }
                out.push_str(&cur);
            }
            _ => out.push_str(line),
        }
    }
    out
}

/// The number of `pub const name: u64 = 1_073_741_824;` as a plain digit string.
fn u64_const(src: &str, name: &str) -> String {
    let at = src
        .find(&format!("pub const {name}: u64 ="))
        .unwrap_or_else(|| panic!("no constant {name}"));
    let tail = &src[at..];
    let eq = tail.find('=').expect("eq") + 1;
    let end = tail.find(';').expect("semicolon");
    tail[eq..end].trim().replace('_', "")
}

/// Every `pub const X_VAR: &str = "KUBECLAW_EXPORT...";` of the config module.
fn variables() -> Vec<String> {
    let src = read_raw(CONFIG);
    let mut out = Vec::new();
    for line in src.lines() {
        let line = line.trim();
        if line.starts_with("pub const ") && line.contains("_VAR: &str = \"KUBECLAW_EXPORT") {
            let open = line.find('"').expect("open") + 1;
            let close = open + line[open..].find('"').expect("close");
            out.push(line[open..close].to_string());
        }
    }
    out
}

fn guide_section(guide: &str) -> &str {
    between(guide, GUIDE_SECTION, "\n## 6. ")
}

fn install_section(install: &str) -> &str {
    between(install, INSTALL_SECTION, "\n## Voice and audio")
}

fn changelog_unreleased(log: &str) -> &str {
    let from = log.find("## [Unreleased]").expect("Unreleased");
    let rest = &log[from + 5..];
    let to = rest.find("\n## [").unwrap_or(rest.len());
    &log[from..from + 5 + to]
}

fn line_starting<'a>(doc: &'a str, start: &str) -> &'a str {
    doc.lines()
        .find(|l| l.starts_with(start))
        .unwrap_or_else(|| panic!("no line starting {start:?}"))
}

#[test]
fn the_guide_section_names_the_convention_token_routes_and_limits() {
    let raw = read_raw(GUIDE);
    let five_r = raw
        .find("## 5r. Capability manifest reference")
        .expect("5r");
    let five_s = raw.find(GUIDE_SECTION).expect("the 5s section");
    assert!(
        five_r < five_s && five_s < raw.find("## 6. What to expect").expect("6"),
        "5s sits between 5r and 6"
    );
    let section = normalise(guide_section(&raw));
    assert_mentions(
        "5s",
        &section,
        &[
            "the coordinator empties `/work/out` immediately before each command and, after the command has produced a result, moves the regular files it left there",
            "`/work/out` is not a place to keep files between calls (keep those elsewhere in `/work`)",
            "A per-call sandbox (no `warm` block) and a sandbox registered with `\"export\": false` never export",
            "a path of at most 8 components, so at most 7 directories above the file",
            "At most 64 files and 600 seconds of moving per call, 300 seconds per file",
            "`[exported out/<path>: <size> bytes, sha256 <hex>, export <id>]`",
            "`[not exported out/<path>: <reason>; it will be deleted before the next command in this sandbox]`",
            "a sibling call waits for the move (up to about 10 minutes) instead of failing `the sandbox is busy`",
            "Outside your own task you can never read the exports of a run the model started or of a live turn",
            "Declare `\"uses\": {\"exports\": true}` in your manifest",
            "The answer of `POST /v1/agent-runs` carries `export_token`",
            "`POST /v1/tasks/<external_id>/export-token` with your service token",
            "`201 {\"export_token\": \"...\", \"expires_at\": \"...\"}`",
            "Call the same route to refresh a token before it expires.",
            "30 days plus the install's retention after the token is minted",
            "is `401 token_revoked`",
            "deleting the capability is `403 via_unknown`",
            "a live manifest that no longer declares `uses.exports` is `403 not_declared`",
            "Rotating the coordinator's signing keys does not revoke it.",
            "`Authorization: Bearer <token>` or in the `x-kubeclaw-export-token` header",
            "| `GET <gateway route>/v1/exports` |",
            "| `GET <gateway route>/v1/exports/<id>` |",
            "| `DELETE <gateway route>/v1/exports/<id>` |",
            "`HEAD` answers `405`",
            "is `204` while its row is still there and `404` once the sweep has removed it",
            "one `404 not_found_error` (`unknown export`)",
            "`429` with `Retry-After: 1` (8 reads per coordinator replica, 2 per capability)",
            "reads have no quota bucket, only those permits",
        ],
    );
}

#[test]
fn the_guide_and_source_texts_agree() {
    let section = normalise(guide_section(&read_raw(GUIDE)));
    let description = rust_string_const(&read_raw(SANDBOX), "EXPORT_SENTENCE");
    assert!(
        description.starts_with("/work/out/ is emptied before each command;"),
        "{description}"
    );
    assert_mentions(
        "5s",
        &section,
        &[&format!("The sandbox description says: `{description}`")],
    );
    let refusal = rust_string_const(&read_raw(WARM_OUT), "CLEAR_REFUSAL");
    assert_mentions("5s", &section, &[&format!("`{refusal}`")]);
    let warm = read_raw(WARM_OUT);
    for needle in [
        "\"exported out/{path}: {size} bytes, sha256 {}, export {id}\"",
        "\"[not exported out/{path}: {}; {KEEP}]\"",
        "const KEEP: &str = \"it will be deleted before the next command in this sandbox\"",
        "pub const MOVE_FILES: usize = 64;",
        "pub const MOVE_BUDGET: Duration = Duration::from_secs(600);",
        "pub const FILE_DEADLINE: Duration = Duration::from_secs(300);",
    ] {
        assert!(warm.contains(needle), "the source lacks {needle}");
    }
    let exports_route = read_raw("crates/coordinator/src/gateway/export_token.rs");
    assert!(
        exports_route.contains("\"export_token\": issued.token"),
        "the token route answers export_token"
    );
    assert!(
        read_raw("crates/coordinator/src/gateway/exports.rs")
            .contains("pub const EXPORT_TOKEN_HEADER: &str = \"x-kubeclaw-export-token\";"),
        "the header the guide names"
    );
}

#[test]
fn the_dropped_files_sentences_are_amended() {
    let guide = read_norm(GUIDE);
    assert_absent(
        GUIDE,
        &guide,
        &[
            "attachments in (with `uses.attachments`); files out are dropped | n/a |",
            "the files its tools produced are dropped",
        ],
    );
    assert_mentions(
        GUIDE,
        &guide,
        &[
            "files a call leaves in `/work/out` are exported and you read them with a retrieval token ([5s](#5s-files-out-of-runs-workout)), other files out are dropped",
            "Files a warm sandbox call writes under `/work/out/` take another road: they are exported to the install's bucket and you read them with the file retrieval token this response carries when you declare `uses.exports` ([5s](#5s-files-out-of-runs-workout)).",
            "so you can read the files your runs left in `/work/out` (section 5s)",
        ],
    );
    let install = read_norm(INSTALL);
    assert_absent(
        INSTALL,
        &install,
        &["- **Files are dropped.** A capability-started run does not deliver files to the user."],
    );
    assert_mentions(
        INSTALL,
        &install,
        &["- **Files as attachments are dropped.** A capability-started run does not deliver files to the user as attachments. Files its sandbox calls leave in `/work/out` are exported instead"],
    );
}

#[test]
fn the_tool_guide_describes_the_out_directory() {
    let tools = read_norm(TOOLS);
    assert_mentions(
        TOOLS,
        &tools,
        &[
            "- **Files out: `/work/out` (run file export).**",
            "a warm sandbox empties `/work/out` before each command and, after the command, streams the regular files it left there",
            "`/work/out` is never a place to keep files between calls (keep them elsewhere in `/work`)",
            "only a warm sandbox exports, a per-call sandbox cannot",
            "`\"export\": false` opts one sandbox out",
            "Size `limits.work_mib` above the largest file you expect (or mount a task volume)",
            "a call that waits on it keeps waiting for the move (up to about 10 minutes) instead of failing `the sandbox is busy`",
            "a live turn behind a large export on a shared conversation pod can stall for minutes",
        ],
    );
}

#[test]
fn install_documents_every_variable_default_and_the_check() {
    let install = read_raw(INSTALL);
    let flat = normalise(&install);
    let vars = variables();
    assert_eq!(
        vars.len(),
        12,
        "the twelve settings of the config module: {vars:?}"
    );
    let defaults: &[(&str, &str)] = &[
        ("KUBECLAW_EXPORTS", "`false`"),
        ("KUBECLAW_EXPORT_S3_PREFIX", "`kubeclaw-exports`"),
    ];
    let src = read_raw(CONFIG);
    let numbers: &[(&str, &str)] = &[
        ("KUBECLAW_EXPORT_FILE_MAX_BYTES", "DEFAULT_FILE_MAX_BYTES"),
        ("KUBECLAW_EXPORT_TASK_MAX_BYTES", "DEFAULT_TASK_MAX_BYTES"),
        (
            "KUBECLAW_EXPORT_PRINCIPAL_MAX_BYTES",
            "DEFAULT_PRINCIPAL_MAX_BYTES",
        ),
        ("KUBECLAW_EXPORT_TOTAL_MAX_BYTES", "DEFAULT_TOTAL_MAX_BYTES"),
        ("KUBECLAW_EXPORT_RETAIN_SECONDS", "DEFAULT_RETAIN_SECONDS"),
    ];
    for var in &vars {
        let prefix = format!("| `{var}` |");
        let row = install
            .lines()
            .find(|l| l.starts_with(&prefix))
            .unwrap_or_else(|| panic!("no coordinator table row for {var}"));
        let row = normalise(row);
        let expected = defaults
            .iter()
            .find(|(v, _)| v == var)
            .map(|(_, d)| d.to_string())
            .or_else(|| {
                numbers
                    .iter()
                    .find(|(v, _)| v == var)
                    .map(|(_, c)| format!("`{}`", u64_const(&src, c)))
            });
        if let Some(default) = expected {
            assert!(
                row.contains(&default),
                "{var}: the row lacks the default {default}: {row}"
            );
        } else {
            assert!(
                row.contains("**required**"),
                "{var}: no default, so required: {row}"
            );
        }
        assert!(
            install_section(&install).contains(&format!("`{var}`")),
            "{var} is named in the Run file export section"
        );
    }
    assert!(
        read_raw("crates/coordinator/src/export/config.rs").contains("1_048_576..=17_179_869_184")
            && read_raw("crates/coordinator/src/export/config.rs").contains("3600..=7_776_000"),
        "the ranges the rows quote"
    );
    assert_mentions(
        "INSTALL",
        &flat,
        &[
            "Digits only, `1048576` to `17179869184`.",
            "Digits only, `3600` to `7776000`.",
            "Digits only; `0` means no limit.",
            "`kubectl -n <namespace> exec deploy/coordinator -- kubeclaw-coordinator export-check`",
            "(`<call> ok` or `<call> failed: <reason>`)",
            "it exits non-zero when any call failed",
            "A store that fails here will fail a real export the same way.",
            "Migration `0133_run_exports.sql` adds the table `run_export`, `warm_sandbox.moving_until` and `sandbox_manifest.export`",
            "it is a `stop` release: scale the coordinators to 0, apply, scale up",
            "the capability (`DELETE /v1/exports/:id`), an operator (`DELETE /admin/exports/:id`), a user or conversation erase or run retention removed",
            "`coordinator.exports.enabled: true`",
            "`coordinator.exports.egress` with its `port` and one or both of `to`",
            "and `cidr` (a block for a store outside the cluster",
            "a store inside the cluster needs a peer with both a namespace and a pod selector, because an `ipBlock` never matches a cluster Service",
            "The export client trusts the operating system's certificate store",
            "the coordinator's other outbound clients stay on the built-in public roots only",
            "A per-call sandbox cannot export",
            "a 256 MiB export needs `limits.work_mib` above 256 (or a task volume)",
            "concurrent calls of different users can overshoot it by what they have in flight",
            "Changing the bucket or prefix.** Existing objects are not moved",
            "a bucket lifecycle rule that expires objects under the prefix",
            "`admin:exports` reads every user's files",
        ],
    );
    // the port and the defaults the Helm values and the component carry agree with what the section says
    let values = read_raw("charts/kubeclaw/values.yaml");
    assert!(values.contains("credentialsSecret: export-bucket-credentials"));
    assert!(values.contains("port: 3900"));
    assert!(read_raw("deploy/components/exports/kustomization.yaml").contains("networkpolicy.yaml"));
    assert!(
        read_raw("crates/coordinator/src/bin/kubeclaw-coordinator.rs").contains("\"export-check\""),
        "the subcommand the section names"
    );
}

#[test]
fn install_documents_every_metric_and_the_sweep_reasons() {
    let install = read_norm(INSTALL);
    let src = read_raw(METRICS);
    let mut names: Vec<String> = Vec::new();
    for part in src.split('"') {
        let is_name = part.starts_with("kubeclaw_export_")
            && part.chars().all(|c| c.is_ascii_lowercase() || c == '_');
        if is_name && !names.iter().any(|n| n == part) {
            names.push(part.to_string());
        }
    }
    assert_eq!(names.len(), 10, "ten families: {names:?}");
    for n in &names {
        assert!(
            install.contains(&format!("| `{n}")),
            "INSTALL's metrics table has no row for {n}"
        );
    }
    assert_mentions(
        "INSTALL",
        &install,
        &[
            "| `kubeclaw_export_sweep_deleted_total{reason}` | counter | export rows the sweep took out together with their object, by reason: `expired` (the retention window ended), `erased` (the user, conversation, run or an operator removed it) or `reclaimed` (an upload that never finished, older than 15 minutes) |",
            "| `kubeclaw_export_sweep_backed_off` | gauge |",
            "| `kubeclaw_export_sweep_failures_total` | counter |",
            "`file_too_large`, `anchor_full`, `principal_full`, `storage_full`, `not_regular`, `bad_name`, `unavailable`, `changed`",
            "`kubeclaw_export_sweep_deleted_total{reason}` (`expired`, `erased`, `reclaimed`)",
        ],
    );
    let sweep = read_raw(SWEEP);
    for reason in ["\"reclaimed\"", "\"expired\"", "\"erased\""] {
        assert!(sweep.contains(reason), "the sweep reports {reason}");
    }
    assert!(
        !sweep.contains("\"deleted\""),
        "the sweep has no deleted reason"
    );
    let warm = read_raw(WARM_OUT);
    for label in [
        "\"file_too_large\"",
        "\"anchor_full\"",
        "\"principal_full\"",
        "\"storage_full\"",
        "\"not_regular\"",
        "\"bad_name\"",
        "\"unavailable\"",
        "\"failed\"",
        "\"changed\"",
    ] {
        assert!(warm.contains(label), "the move reports {label}");
    }
}

#[test]
fn install_names_garage_and_seaweedfs_and_does_not_recommend_minio() {
    let section = normalise(install_section(&read_raw(INSTALL)));
    assert_mentions(
        "Run file export",
        &section,
        &[
            "Any S3-compatible store works. Two were tested: **Garage** (the lightweight choice, single node is enough) and **SeaweedFS** (Apache-2.0, heavier",
            "Neither is shipped in the chart.",
            "**MinIO is not recommended**: the project is no longer maintained",
            "set `metadata_fsync = true` and `data_fsync = true`, and on a single node use the `sqlite` metadata engine (`db_engine = \"sqlite\"`)",
            "`garage bucket create <bucket>`, `garage key create <name>`, `garage bucket allow --read --write --owner <bucket> --key <name>`",
            "put a TLS proxy in front of it",
            "Scope the key to that bucket alone",
            "**A Secret** `export-bucket-credentials`",
            "`access-key-id` and `secret-access-key`",
            "the `warm-sandboxes` component",
        ],
    );
}

#[test]
fn admin_api_lists_the_routes_and_the_resource() {
    let admin = read_raw(ADMIN);
    for heading in [
        "### GET /v1/exports",
        "### GET /v1/exports/:id",
        "### GET /v1/exports/:id/content",
        "### GET /admin/exports",
        "### GET /admin/exports/:id",
        "### GET /admin/exports/:id/content",
        "### DELETE /admin/exports/:id",
    ] {
        assert!(
            admin.lines().any(|l| l.trim_end() == heading),
            "ADMIN-API has no heading {heading:?}"
        );
    }
    let flat = normalise(&admin);
    assert_mentions(
        ADMIN,
        &flat,
        &[
            "`admin:exports`",
            "delegated access grants never reach exports",
            "A repeated or unknown id is `204` too",
            "Users have no delete.",
            "`X-Kubeclaw-Export-Sha256`",
            "or `admin:exports` (or `admin:*`) sees every user's data of that kind",
        ],
    );
    let install = read_norm(INSTALL);
    assert_mentions(
        INSTALL,
        &install,
        &["| `admin:exports` | listing and reading the files runs exported (`read`), deleting them (`admin`) |"],
    );
}

#[test]
fn the_task_workspaces_sentence_is_amended() {
    let doc = read_norm(WORKSPACES);
    assert_absent(
        WORKSPACES,
        &doc,
        &["It is a scratch workspace: results leave through tool results and attachments."],
    );
    assert_mentions(
        WORKSPACES,
        &doc,
        &["It is a scratch workspace: results leave through tool results, attachments and `/work/out` exports (`docs/specs/2026-12-30-v2-run-file-export.md`)."],
    );
}

#[test]
fn the_spec_text_matches_what_was_built() {
    let spec = read_norm(SPEC);
    assert_mentions(
        SPEC,
        &spec,
        &[
            "Status: approved design, not built.",
            "Deleting the capability from the registry is `403` (`via_unknown`), and so is a live manifest that no longer declares `uses.exports` (`not_declared`); both are read on every use.",
            "A repeated delete is `204` while the row still exists (`erasing`), and the one `404` once the sweep has removed it.",
            "`kubeclaw_export_sweep_deleted_total{reason=\"expired\"|\"erased\"|\"reclaimed\"}`",
            "`kubeclaw_export_sweep_backed_off` (gauge",
            "(a path of at most 8 components, so at most 7 directories above the file)",
            "depth at most 8 path components (`too_deep`; the same limit as section 7)",
            "`HEAD` on a content route answers `405`.",
        ],
    );
    assert_absent(
        SPEC,
        &spec,
        &[
            "Deleting the capability from the registry is `401` (`via_unknown`).",
            "(any depth up to 8 directories)",
            "|\"deleted\"|",
            "An id of the anchor that is already gone is `204` too.",
        ],
    );
}

#[test]
fn project_state_has_the_row_the_bullet_and_the_risks() {
    let raw = read_raw(STATE);
    assert_table_row(STATE, &raw, ROW_TITLE);
    let row = normalise(line_starting(&raw, ROW_TITLE));
    for needle in [
        "docs/specs/2026-12-30-v2-run-file-export.md",
        "`/work/out/`",
        "`kubeclaw-exec out`",
        "`admin:exports`",
        "`typ` `export-read`, `aud` `kubeclaw-export`",
        "`POST /v1/tasks/:external_id/export-token`",
        "Migration `0133`, 12 variables, 10 metric families",
        "`deploy/components/exports`",
        "`kubeclaw-coordinator export-check`",
        "Risks 618 to 628.",
    ] {
        assert!(
            row.contains(&normalise(needle)),
            "the status row lacks {needle:?}"
        );
    }
    let bullet = normalise(line_starting(&raw, BULLET));
    for needle in [
        "docs/specs/2026-12-30-v2-run-file-export.md",
        "one migration (`0133_run_exports.sql`, a table, two columns)",
        "one executor subcommand (`kubeclaw-exec out`)",
        "12 new coordinator variables",
        "10 metric families (`kubeclaw_export_*`)",
        "11 accepted risks (618 to 628); highest accepted risk 628 (next is 629)",
    ] {
        assert!(
            bullet.contains(&normalise(needle)),
            "the bullet lacks {needle:?}"
        );
    }
    let titles = [
        (618, "618. **Exported bytes are never seen by output rules or guards, only their metadata (run file export).**"),
        (619, "619. **A file retrieval token is a bearer credential valid for weeks (run file export).**"),
        (620, "620. **A file that is not exported is deleted by the next call's clear (run file export).**"),
        (621, "621. **A move lengthens the call's claim and can stall a shared pod for minutes (run file export).**"),
        (622, "622. **Exports depend on an object store the project does not ship (run file export).**"),
        (623, "623. **Streaming hundreds of mebibytes through `pods/exec` loads the API server (run file export).**"),
        (624, "624. **An operator with `read admin:exports` reads users' files (run file export).**"),
        (625, "625. **Export reads have no quota bucket (run file export).**"),
        (626, "626. **The install-wide storage cap can be overshot by in-flight reservations (run file export).**"),
        (627, "627. **Changing the bucket or the prefix orphans the existing objects (run file export).**"),
        (628, "628. **The export client trusts the operating system's certificate store (run file export).**"),
    ];
    for (n, title) in titles {
        assert!(
            raw.lines().any(|l| l.starts_with(title)),
            "risk {n} lacks its exact heading"
        );
        assert!(risk_exists(&raw, n));
    }
    assert!(highest_risk(&raw) >= 628, "no accepted risk is removed");
    let flat = normalise(&raw);
    assert_mentions(
        STATE,
        &flat,
        &[
            "so the tool output rules (risk 398) and the `on_tool_result` guards judge only the metadata line the model receives",
            "Rotating the signing keys does not revoke it, because retired keys keep verifying what they signed.",
            "The result names each refused file (files beyond the per-call limits are only counted) and says they will be deleted.",
            "(8 per coordinator replica, 2 per capability or user",
            "Its durability (Garage's fsync defaults are off), its TLS and its backups are the operator's.",
        ],
    );
}

#[test]
fn the_changelog_doc_tests_and_gate_lists_name_the_work() {
    let log = read_raw("CHANGELOG.md");
    let unreleased = normalise(changelog_unreleased(&log));
    assert_mentions(
        "Unreleased",
        &unreleased,
        &[
            "- Run file export: on a warm sandbox the coordinator empties `/work/out/` before each `kubeclaw/sandbox_exec` command",
            "Off unless `KUBECLAW_EXPORTS=true`.",
            "the migration `0133_run_exports.sql` (the release carries a migration, so it is a `stop` release",
            "- Sandbox manifests: `\"export\": false` opts a warm sandbox out of run file export",
            "- Gateway: `GET /v1/exports`, `GET /v1/exports/<id>` and `DELETE /v1/exports/<id>`",
            "`POST /v1/tasks/<external_id>/export-token`",
            "- Capability manifests: `uses.exports` (boolean)",
            "the new resource `admin:exports`",
        ],
    );
    for rel in [
        "crates/store/migrations/0133_run_exports.sql",
        "deploy/components/exports/kustomization.yaml",
    ] {
        assert!(repo_root().join(rel).exists(), "{rel} exists");
    }
    assert_mentions(
        "docs/DOC-TESTS.md",
        &read_norm("docs/DOC-TESTS.md"),
        &[
            "`docs_run_file_export.rs`",
            "`Files out of runs (`/work/out`)` section",
        ],
    );
    assert!(
        read_raw("e2e/gate/no-cluster.txt")
            .lines()
            .any(|l| l.trim() == "docs_run_file_export"),
        "docs_run_file_export is a no-cluster file"
    );
    assert!(
        read_raw("e2e/gate/baseline-durations.txt")
            .lines()
            .any(|l| l.split_whitespace().nth(1) == Some("docs_run_file_export")),
        "the baseline durations list docs_run_file_export"
    );
}

#[test]
fn the_new_text_avoids_the_words_identifiers_and_paths_public_docs_avoid() {
    let guide = read_raw(GUIDE);
    let tools = read_raw(TOOLS);
    let install = read_raw(INSTALL);
    let state = read_raw(STATE);
    let log = read_raw("CHANGELOG.md");
    let mut texts: Vec<(String, String)> = vec![
        ("guide section".into(), guide_section(&guide).to_string()),
        (
            "tool guide bullet".into(),
            line_starting(&tools, "- **Files out: `/work/out`").to_string(),
        ),
        (
            "install section".into(),
            install_section(&install).to_string(),
        ),
        (
            "install bullet".into(),
            line_starting(&install, "- **Files as attachments are dropped.**").to_string(),
        ),
        (
            "status row".into(),
            line_starting(&state, ROW_TITLE).to_string(),
        ),
        ("bullet".into(), line_starting(&state, BULLET).to_string()),
        (
            "changelog".into(),
            changelog_unreleased(&log)
                .lines()
                .filter(|l| {
                    l.starts_with("- Run file export")
                        || l.starts_with("- Sandbox manifests: `\"export\"")
                        || l.contains("/v1/exports")
                        || l.starts_with("- Capability manifests: `uses.exports`")
                })
                .collect::<Vec<_>>()
                .join("\n"),
        ),
    ];
    for n in 618..=628 {
        texts.push((
            format!("risk {n}"),
            line_starting(&state, &format!("{n}. **")).to_string(),
        ));
    }
    let banned_words = [
        joined(&["pro", "gramme"]),
        joined(&["cy", "cle"]),
        joined(&["cy", "cles"]),
        joined(&["ro", "und"]),
        joined(&["ro", "unds"]),
        joined(&["wa", "ve"]),
        joined(&["wa", "ves"]),
        joined(&["lo", "calstack"]),
        joined(&["ce", "ph"]),
        joined(&["ba", "ckblaze"]),
        joined(&["wa", "sabi"]),
        joined(&["cloud", "flare"]),
    ];
    let paths = [
        joined(&["/ho", "me/"]),
        joined(&[".super", "powers"]),
        joined(&["/t", "mp/"]),
        joined(&["fe", "at/"]),
        joined(&["work", "tree"]),
    ];
    for (name, text) in &texts {
        assert!(!text.is_empty(), "{name} is empty");
        for p in &paths {
            assert!(!text.contains(p.as_str()), "{name} must not contain {p:?}");
        }
        for token in text
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .filter(|t| !t.is_empty())
        {
            let t = token.to_lowercase();
            assert!(
                !banned_words.contains(&t),
                "{name} must not contain the word {t:?}"
            );
            assert!(
                !is_requirement_id(token),
                "{name} must not contain the identifier {token:?}"
            );
        }
    }
}

fn is_requirement_id(token: &str) -> bool {
    token
        .strip_prefix("EX")
        .is_some_and(|d| !d.is_empty() && d.len() <= 2 && d.bytes().all(|b| b.is_ascii_digit()))
}

fn scan(dir: &std::path::Path, skip: &[std::path::PathBuf], out: &mut Vec<String>) {
    for entry in std::fs::read_dir(dir).expect("read_dir").flatten() {
        let path = entry.path();
        let name = entry.file_name();
        if name == "target" || name == "node_modules" || name == ".git" {
            continue;
        }
        if skip.iter().any(|s| path.starts_with(s)) {
            continue;
        }
        if path.is_dir() {
            scan(&path, skip, out);
        } else if matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("rs" | "md" | "json" | "yaml" | "toml")
        ) {
            if let Ok(text) = std::fs::read_to_string(&path) {
                if let Some(id) = text
                    .split(|c: char| !c.is_ascii_alphanumeric())
                    .find(|t| is_requirement_id(t))
                {
                    out.push(format!("{}: {id}", path.display()));
                }
            }
        }
    }
}

#[test]
fn requirement_ids_appear_only_in_the_spec_and_this_file() {
    let root = repo_root();
    let skip = vec![
        root.join("docs/specs"),
        root.join("e2e/tests/docs_run_file_export.rs"),
        root.join("e2e/target"),
    ];
    let mut found = Vec::new();
    for dir in [
        "docs",
        "crates",
        "reference",
        "e2e/tests",
        "charts",
        "deploy",
    ] {
        scan(&root.join(dir), &skip, &mut found);
    }
    assert!(
        found.is_empty(),
        "requirement ids outside the spec: {found:?}"
    );
    let log = read_raw("CHANGELOG.md");
    assert!(
        !log.split(|c: char| !c.is_ascii_alphanumeric())
            .any(is_requirement_id),
        "no requirement id in the changelog"
    );
}

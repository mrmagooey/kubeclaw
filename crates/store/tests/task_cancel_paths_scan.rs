//! Every statement in the store that sets a task to `cancelled` is a listed cancel path
//! (docs/specs/2026-12-29-v2-task-cancel-events.md 4.2), and every path listed as sending reaches the event write.
//!
//! The scan reads `src/**/*.rs` and `migrations/*.sql` of this crate. A write is `UPDATE task [alias] SET ...` whose SET list sets
//! `status` to `'cancelled'`, or an `INSERT INTO task` statement that holds `'cancelled'` (the refused start of `create_task`).
//! Its enclosing item is the Rust `fn` it sits in, or, in SQL, the `CREATE [OR REPLACE] FUNCTION` that holds it. For SQL only the
//! latest definition of a function (by migration order) is scanned: the earlier bodies were replaced and never run again.
//!
//! Not in scope, because they are not task cancels: `agent_run`'s own `status = 'cancelled'` (mirrored from its task after the
//! task ended, in `agent_run.rs`), `approval_request`'s `state = 'cancelled'` (an approval, not a task), the CHECK constraints
//! and partial indexes that name the value, and reads such as `WHERE status = 'cancelled'` (`task_output.rs`).
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Policy {
    /// The enclosing item writes the event rows (`enqueue_in_tx`, `cancel_event_ctes` or an `INSERT INTO task_event_outbox`).
    Sends,
    /// No event, for the reason given.
    Excluded(&'static str),
}

/// One row of the cancel-path table: the path in the spec's words, where its write is, and its event policy.
struct PathRow {
    path: &'static str,
    /// `src/<file>.rs` or `migrations` (a SQL function, by its latest definition).
    file: &'static str,
    item: &'static str,
    policy: Policy,
}

const MIGRATIONS: &str = "migrations";

/// docs/specs/2026-12-29-v2-task-cancel-events.md 4.2, row by row.
const TABLE: &[PathRow] = &[
    PathRow {
        path: "The model's `kubeclaw/cancel_task` (user): `cancel_owned_task` via `finish_cancel`",
        file: "src/task.rs",
        item: "finish_cancel",
        policy: Policy::Sends,
    },
    PathRow {
        path: "Admin cancel, agent-runs API cancel: `cancel_task_as` via `finish_cancel` (`admin:`, `api:`)",
        file: "src/task.rs",
        item: "finish_cancel",
        policy: Policy::Sends,
    },
    PathRow {
        path: "A capability cancels a run through the agent-runs route: `cancel_task_labelled` via `finish_cancel`",
        file: "src/task.rs",
        item: "finish_cancel",
        policy: Policy::Sends,
    },
    PathRow {
        path: "A capability cancels its own task: `cancel_by_capability`",
        file: "src/task.rs",
        item: "cancel_by_capability",
        policy: Policy::Sends,
    },
    PathRow {
        path: "A removed capability, or `uses.tasks` withdrawn: `cancel_removed_capabilities`",
        file: "src/task.rs",
        item: "cancel_removed_capabilities",
        policy: Policy::Sends,
    },
    PathRow {
        path: "A removed tool, or `background` withdrawn (Jobs): `cancel_removed_tools`",
        file: "src/task.rs",
        item: "cancel_removed_tools",
        policy: Policy::Sends,
    },
    PathRow {
        path: "A disabled principal's Jobs and agent runs: `cancel_disabled_principal_jobs`",
        file: "src/task.rs",
        item: "cancel_disabled_principal_jobs",
        policy: Policy::Sends,
    },
    PathRow {
        path: "An unstarted agent run undone: `cancel_task_system`",
        file: "src/task.rs",
        item: "cancel_task_system",
        policy: Policy::Sends,
    },
    PathRow {
        path: "A start refused at creation (`quota`, `anonymous`, `task_limit`): `create_task` insert",
        file: "src/task.rs",
        item: "create_task_inner",
        policy: Policy::Sends,
    },
    PathRow {
        path: "A conversation erase, delete or channel cascade: trigger `cancel_tasks_of_conversation`",
        file: MIGRATIONS,
        item: "cancel_tasks_of_conversation",
        policy: Policy::Sends,
    },
    PathRow {
        path: "Children of an ended task: trigger `task_cancel_children`",
        file: MIGRATIONS,
        item: "task_cancel_children",
        policy: Policy::Excluded("a child has no row selected (`parent_task_id IS NOT NULL`)"),
    },
    PathRow {
        path: "A principal erase, operator or self: `cancel_task_for_erase`, and the store erase update",
        file: "src/principal_erase.rs",
        item: "erase_principal_rows_once",
        policy: Policy::Excluded("principal erase"),
    },
];

/// What a sending item's body holds: the transactional enqueue, the batch CTEs, or (in SQL) the insert itself. A mention of the
/// module alone (such as `task_event_outbox::hook_names()`) is not enough.
const ENQUEUE_MARKERS: [&str; 3] = [
    "enqueue_in_tx(",
    "cancel_event_ctes(",
    "INSERT INTO task_event_outbox",
];

/// A write of `cancelled` to a task: the table key of its enclosing item, and where it is (`file:line`).
#[derive(Debug)]
struct Hit {
    file: String,
    item: String,
    at: String,
}

fn collapse(s: &str) -> String {
    s.replace("\\\n", " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// The statement starting at `from`: up to `;`, or, in Rust source, the end of the string literal.
fn statement(text: &str, from: usize, rust: bool) -> &str {
    let rest = &text[from..];
    let bytes = rest.as_bytes();
    for (i, b) in bytes.iter().enumerate() {
        if *b == b';' || (rust && *b == b'"' && (i == 0 || bytes[i - 1] != b'\\')) {
            return &rest[..i];
        }
    }
    rest
}

/// Byte offsets of every statement in `text` that writes `cancelled` to a task.
fn write_offsets(text: &str, rust: bool) -> Vec<usize> {
    let mut out = Vec::new();
    for (kw, insert) in [("UPDATE task", false), ("INSERT INTO task", true)] {
        let mut at = 0;
        while let Some(i) = text[at..].find(kw) {
            let start = at + i;
            at = start + kw.len();
            let next = text[at..].chars().next();
            if !matches!(next, Some(c) if c.is_whitespace() || c == '\\' || c == '(') {
                continue; // task_event_outbox, task_group, ...
            }
            let stmt = collapse(statement(text, start, rust));
            let writes = if insert {
                stmt.contains("'cancelled'")
            } else {
                set_list(&stmt).is_some_and(|set| {
                    set.contains("status = 'cancelled'")
                        || (set.contains("status = CASE") && set.contains("'cancelled'"))
                })
            };
            if writes {
                out.push(start);
            }
        }
    }
    out
}

/// The SET list of a collapsed `UPDATE task [alias] SET ...` statement.
fn set_list(stmt: &str) -> Option<&str> {
    let after = &stmt["UPDATE task".len()..];
    let set = after.find(" SET ")?;
    // only an alias may sit between the table and SET
    if after[..set].split_whitespace().count() > 1 {
        return None;
    }
    let list = &after[set + " SET ".len()..];
    let end = [" WHERE ", " FROM ", " RETURNING "]
        .iter()
        .filter_map(|k| list.find(k))
        .min()
        .unwrap_or(list.len());
    Some(&list[..end])
}

fn line_of(text: &str, offset: usize) -> usize {
    text[..offset].matches('\n').count() + 1
}

/// The name of a Rust `fn` declared on this line, if any.
fn fn_name(line: &str) -> Option<&str> {
    let mut l = line.trim_start();
    for prefix in [
        "pub(crate) ",
        "pub(super) ",
        "pub ",
        "const ",
        "async ",
        "unsafe ",
    ] {
        l = l.strip_prefix(prefix).unwrap_or(l);
    }
    let l = l.strip_prefix("fn ")?;
    let end = l.find(['(', '<'])?;
    Some(&l[..end])
}

/// Rust items of a file: (name, first line, body text up to the next top-level closing brace).
fn rust_items(text: &str) -> Vec<(String, usize, String)> {
    let mut items = Vec::new();
    let mut offset = 0;
    for (n, line) in text.split_inclusive('\n').enumerate() {
        if let Some(name) = fn_name(line) {
            let rest = &text[offset..];
            let end = rest.find("\n}\n").map_or(rest.len(), |e| e + 2);
            items.push((name.to_string(), n + 1, rest[..end].to_string()));
        }
        offset += line.len();
    }
    items
}

/// SQL functions of a migration: (name, body between the `$$` quotes, offset of the body).
fn sql_functions(text: &str) -> Vec<(String, String, usize)> {
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(i) = text[at..].find("FUNCTION ") {
        let start = at + i;
        at = start + "FUNCTION ".len();
        let head = text[..start].trim_end();
        if !(head.ends_with("CREATE") || head.ends_with("CREATE OR REPLACE")) {
            continue;
        }
        let Some(paren) = text[at..].find('(') else {
            continue;
        };
        let name = text[at..at + paren].trim().to_string();
        let Some(open) = text[at..].find("$$").map(|o| at + o + 2) else {
            continue;
        };
        let close = text[open..].find("$$").map_or(text.len(), |c| open + c);
        out.push((name, text[open..close].to_string(), open));
        at = close;
    }
    out
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .map(|e| e.unwrap().path())
        .collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            rust_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

/// The writes under `root` (`src/` and `migrations/`), and the body of every enclosing item by (file, item).
fn scan(root: &Path) -> (Vec<Hit>, BTreeMap<(String, String), String>) {
    let mut hits = Vec::new();
    let mut bodies = BTreeMap::new();
    let mut files = Vec::new();
    rust_files(&root.join("src"), &mut files);
    for path in files {
        let text = std::fs::read_to_string(&path).unwrap();
        let rel = path
            .strip_prefix(root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let items = rust_items(&text);
        for (name, _, body) in &items {
            bodies
                .entry((rel.clone(), name.clone()))
                .or_insert_with(|| body.clone());
        }
        for off in write_offsets(&text, true) {
            let line = line_of(&text, off);
            let item = items
                .iter()
                .rev()
                .find(|(_, first, _)| *first <= line)
                .map_or("(top level)".to_string(), |(n, _, _)| n.clone());
            hits.push(Hit {
                file: rel.clone(),
                item,
                at: format!("{rel}:{line}"),
            });
        }
    }
    let mut sql: Vec<PathBuf> = std::fs::read_dir(root.join(MIGRATIONS))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "sql"))
        .collect();
    sql.sort();
    // latest definition of each function wins; a write outside any function is reported as top level
    let mut latest: BTreeMap<String, (String, String, usize)> = BTreeMap::new();
    for path in &sql {
        let text = std::fs::read_to_string(path).unwrap();
        let file = path.file_name().unwrap().to_string_lossy().to_string();
        let funcs = sql_functions(&text);
        for off in write_offsets(&text, false) {
            let inside = funcs
                .iter()
                .any(|(_, body, start)| off >= *start && off < start + body.len());
            if !inside {
                hits.push(Hit {
                    file: MIGRATIONS.to_string(),
                    item: "(top level)".to_string(),
                    at: format!("{MIGRATIONS}/{file}:{}", line_of(&text, off)),
                });
            }
        }
        for (name, body, start) in funcs {
            latest.insert(name, (file.clone(), body, line_of(&text, start)));
        }
    }
    for (name, (file, body, first)) in latest {
        for off in write_offsets(&body, false) {
            hits.push(Hit {
                file: MIGRATIONS.to_string(),
                item: name.clone(),
                at: format!("{MIGRATIONS}/{file}:{}", first + line_of(&body, off) - 1),
            });
        }
        bodies.insert((MIGRATIONS.to_string(), name), body);
    }
    (hits, bodies)
}

/// Everything wrong with the tree under `root` against `table`; empty when every write is listed and every row holds.
fn problems(root: &Path, table: &[PathRow]) -> Vec<String> {
    let (hits, bodies) = scan(root);
    let listed: BTreeSet<(&str, &str)> = table.iter().map(|r| (r.file, r.item)).collect();
    let mut out = Vec::new();
    for h in &hits {
        if !listed.contains(&(h.file.as_str(), h.item.as_str())) {
            out.push(format!(
                "unlisted write of cancelled: {} in {}",
                h.at, h.item
            ));
        }
    }
    let hit_keys: BTreeSet<(&str, &str)> = hits
        .iter()
        .map(|h| (h.file.as_str(), h.item.as_str()))
        .collect();
    for r in table {
        if !hit_keys.contains(&(r.file, r.item)) {
            out.push(format!(
                "listed path with no write: {} {} ({})",
                r.file, r.item, r.path
            ));
        }
        if r.policy == Policy::Sends {
            let body = bodies.get(&(r.file.to_string(), r.item.to_string()));
            if !body.is_some_and(|b| ENQUEUE_MARKERS.iter().any(|m| b.contains(m))) {
                out.push(format!(
                    "sending path without the event write: {} {} ({})",
                    r.file, r.item, r.path
                ));
            }
        }
    }
    out
}

fn crate_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

#[test]
fn every_write_of_cancelled_is_a_listed_path() {
    // positive control: the scan sees a write for every listed item (the trigger's replaced bodies are not counted)
    let (hits, _) = scan(&crate_root());
    let listed: BTreeSet<(&str, &str)> = TABLE.iter().map(|r| (r.file, r.item)).collect();
    assert_eq!(hits.len(), listed.len(), "{hits:#?}");
    for r in TABLE {
        if let Policy::Excluded(why) = r.policy {
            assert!(!why.is_empty(), "{}", r.path);
        }
    }
    let found = problems(&crate_root(), TABLE);
    assert!(found.is_empty(), "{found:#?}");
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let p = e.unwrap().path();
        let dest = to.join(p.file_name().unwrap());
        if p.is_dir() {
            copy_tree(&p, &dest);
        } else {
            std::fs::copy(&p, &dest).unwrap();
        }
    }
}

#[test]
fn the_scan_fails_on_an_unlisted_write() {
    let root = std::env::temp_dir().join(format!("kubeclaw-cancel-scan-{}", uuid::Uuid::new_v4()));
    copy_tree(&crate_root().join("src"), &root.join("src"));
    copy_tree(&crate_root().join(MIGRATIONS), &root.join(MIGRATIONS));
    // positive control: the copy is as clean as the tree
    assert_eq!(problems(&root, TABLE), Vec::<String>::new());
    // an unlisted write in a new function, in Rust and in a migration
    std::fs::write(
        root.join("src/extra.rs"),
        "pub async fn quietly_cancel(pool: &PgPool, id: Uuid) {\n    \
         sqlx::query(\"UPDATE task SET status = 'cancelled', ended_at = now() WHERE id = $1\").bind(id);\n    \
         let _ = crate::task_event_outbox::hook_names();\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join(MIGRATIONS).join("9999_extra.sql"),
        "CREATE FUNCTION quietly_cancel_sql() RETURNS trigger AS $$\nBEGIN\n    \
         UPDATE task t SET ended_at = now(), status = 'cancelled' WHERE t.id = OLD.id;\n    RETURN OLD;\nEND;\n$$ LANGUAGE plpgsql;\n",
    )
    .unwrap();
    // and a table with a sending row that does not send (naming the outbox module is not sending), and a row that matches no write
    let mut table: Vec<PathRow> = TABLE
        .iter()
        .map(|r| PathRow {
            path: r.path,
            file: r.file,
            item: r.item,
            policy: r.policy,
        })
        .collect();
    table.push(PathRow {
        path: "a write listed as sending without the event write",
        file: "src/extra.rs",
        item: "quietly_cancel",
        policy: Policy::Sends,
    });
    table.push(PathRow {
        path: "a row with no write",
        file: "src/task.rs",
        item: "no_such_fn",
        policy: Policy::Sends,
    });
    let found = problems(&root, &table);
    std::fs::remove_dir_all(&root).unwrap();
    assert_eq!(
        found,
        vec![
            "unlisted write of cancelled: migrations/9999_extra.sql:3 in quietly_cancel_sql".to_string(),
            "sending path without the event write: src/extra.rs quietly_cancel (a write listed as sending without the event write)"
                .to_string(),
            "listed path with no write: src/task.rs no_such_fn (a row with no write)".to_string(),
            "sending path without the event write: src/task.rs no_such_fn (a row with no write)".to_string(),
        ],
        "the Rust write is listed in the extended table, so only the SQL one is unlisted"
    );
    // without the extra row the Rust write is reported as unlisted too
    let root2 = std::env::temp_dir().join(format!("kubeclaw-cancel-scan-{}", uuid::Uuid::new_v4()));
    copy_tree(&crate_root().join("src"), &root2.join("src"));
    copy_tree(&crate_root().join(MIGRATIONS), &root2.join(MIGRATIONS));
    std::fs::write(
        root2.join("src/extra.rs"),
        "pub async fn quietly_cancel(pool: &PgPool, id: Uuid) {\n    \
         sqlx::query(\"UPDATE task SET status = 'cancelled', ended_at = now() WHERE id = $1\").bind(id);\n}\n",
    )
    .unwrap();
    let found = problems(&root2, TABLE);
    std::fs::remove_dir_all(&root2).unwrap();
    assert_eq!(
        found,
        vec!["unlisted write of cancelled: src/extra.rs:2 in quietly_cancel".to_string()]
    );
}

#[test]
fn the_coordinator_erase_path_does_not_call_cancel_task_as() {
    let path = crate_root().join("../coordinator/src/principal_erase.rs");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    assert!(
        text.contains("cancel_task_for_erase("),
        "the erase cancels through the function that writes no event"
    );
    assert!(
        !text.contains("cancel_task_as("),
        "cancel_task_as sends the event; an erase must not"
    );
}

/// The single-task cancels whose writes key on `finish_cancel` in the table, and how each reaches it with the event switch.
/// `CancelEvents::Skip` belongs to the erase alone, and the erase function is called only by the coordinator's principal erase.
const SEND_WRAPPERS: [&str; 3] = [
    "cancel_owned_task",
    "cancel_task_as",
    "cancel_task_labelled",
];

/// The non-test Rust sources of the workspace under `workspace`: `crates/*/src`, `reference/*/src`, `conformance/*/src`.
fn workspace_sources(workspace: &Path) -> Vec<(String, String)> {
    let mut files = Vec::new();
    for group in ["crates", "reference", "conformance"] {
        let Ok(dir) = std::fs::read_dir(workspace.join(group)) else {
            continue;
        };
        let mut members: Vec<PathBuf> = dir.map(|e| e.unwrap().path()).collect();
        members.sort();
        for m in members {
            if m.join("src").is_dir() {
                rust_files(&m.join("src"), &mut files);
            }
        }
    }
    files
        .into_iter()
        .map(|p| {
            let rel = p
                .strip_prefix(workspace)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            (rel, std::fs::read_to_string(&p).unwrap())
        })
        .collect()
}

/// Everything wrong with how the single-task cancels choose to send: empty when only `cancel_task_for_erase` skips, every listed
/// wrapper sends, and the erase function has one caller, the coordinator's principal erase.
fn event_switch_problems(workspace: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let task = std::fs::read_to_string(workspace.join("crates/store/src/task.rs")).unwrap();
    let items = rust_items(&task);
    let body = |name: &str| {
        items
            .iter()
            .find(|(n, _, _)| n == name)
            .map_or("", |(_, _, b)| b.as_str())
    };
    let skips: Vec<&str> = items
        .iter()
        .filter(|(_, _, b)| b.contains("CancelEvents::Skip"))
        .map(|(n, _, _)| n.as_str())
        .collect();
    if skips != ["cancel_task_for_erase"] || task.matches("CancelEvents::Skip").count() != 1 {
        out.push(format!(
            "CancelEvents::Skip must appear once, in cancel_task_for_erase: found in {skips:?}"
        ));
    }
    for name in SEND_WRAPPERS {
        if !body(name).contains("CancelEvents::Send") {
            out.push(format!("{name} must pass CancelEvents::Send"));
        }
    }
    for (path, code) in workspace_sources(workspace) {
        let calls = code.matches("cancel_task_for_erase(").count()
            - code.matches("fn cancel_task_for_erase(").count();
        let allowed = usize::from(path == "crates/coordinator/src/principal_erase.rs");
        if calls != allowed {
            out.push(format!(
                "{path}: {calls} call(s) of cancel_task_for_erase, expected {allowed}"
            ));
        }
    }
    out
}

#[test]
fn only_the_principal_erase_cancels_without_an_event() {
    let workspace = crate_root().join("../..");
    // positive control: the sources were found
    assert!(workspace_sources(&workspace).len() > 100);
    let found = event_switch_problems(&workspace);
    assert!(found.is_empty(), "{found:#?}");
}

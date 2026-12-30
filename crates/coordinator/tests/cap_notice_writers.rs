//! The closed `end_reason` / `actor` mapping pinned against what every real writer stores
//! (docs/specs/2026-12-26-v2-guard-coverage.md GC17, sections 4 and 9.2).
mod common;

use common::*;
use kubeclaw_coordinator::task::cap_notice::{is_erased, pair_of, Actor, EndReason};
use kubeclaw_store::task::{self, CancelTaskOutcome, CreateOutcome, NewTask, TaskRow};
use kubeclaw_store::PrincipalId;
use serde_json::json;
use sqlx::PgPool;
use std::path::{Path, PathBuf};

async fn stored(pool: &PgPool, id: task::TaskId) -> TaskRow {
    task::get_task(pool, id).await.unwrap().unwrap()
}

fn pair(row: &TaskRow) -> (&'static str, &'static str) {
    let (r, a) = pair_of(row);
    (r.as_str(), a.as_str())
}

async fn world() -> (PgPool, kubeclaw_test_support::Guard, PrincipalId) {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let t = task_world(&pool, json!({"tasks": true}), true).await;
    (pool, g, t.principal)
}

async fn mark_ended(pool: &PgPool, p: PrincipalId, ext: &str) -> task::TaskRow {
    running_task(pool, p, "c1", ext).await
}

#[tokio::test]
async fn every_writer_maps_as_the_table_says() {
    let (pool, _g, p) = world().await;
    let actor = insert_user(&pool, "operator").await;

    // A user's own cancel (the model tool), an operator cancel, the agent-run API's cancel.
    let t = mark_ended(&pool, p, "own").await;
    let out = task::cancel_owned_task(&pool, p, "chan-1", "c1", t.id)
        .await
        .unwrap();
    assert!(matches!(out, CancelTaskOutcome::Cancelled));
    let row = stored(&pool, t.id).await;
    assert!(row.cancelled_by.as_deref().unwrap().starts_with("tool:"));
    assert_eq!(pair(&row), ("cancelled", "user"));
    assert!(!is_erased(&row));

    let t = mark_ended(&pool, p, "adm").await;
    task::admin_cancel_task(&pool, t.id, actor).await.unwrap();
    let row = stored(&pool, t.id).await;
    assert!(row.cancelled_by.as_deref().unwrap().starts_with("admin:"));
    assert_eq!(pair(&row), ("cancelled", "operator"));

    let t = mark_ended(&pool, p, "api").await;
    task::cancel_task_as(&pool, t.id, actor, "api")
        .await
        .unwrap();
    let row = stored(&pool, t.id).await;
    assert!(row.cancelled_by.as_deref().unwrap().starts_with("api:"));
    assert_eq!(pair(&row), ("cancelled", "user"));

    // A cancel labelled by a capability (the agent-runs route, or a capability ending its own task) reads as the capability;
    // a system cancel with a reason falls to the catch-all.
    let t = mark_ended(&pool, p, "label").await;
    task::cancel_task_labelled(&pool, t.id, p, "capability:echo", "capability:echo")
        .await
        .unwrap();
    let row = stored(&pool, t.id).await;
    assert_eq!(row.cancelled_by.as_deref(), Some("capability:echo"));
    assert_eq!(pair(&row), ("cancelled", "capability"));

    // A capability ending its own task.
    let t = mark_ended(&pool, p, "self-cancel").await;
    assert!(matches!(
        task::cancel_by_capability(
            &pool,
            "echo",
            "self-cancel",
            Some("done early"),
            task::ResultFiltered::None
        )
        .await
        .unwrap(),
        task::CapabilityCancelOutcome::Cancelled(_)
    ));
    let row = stored(&pool, t.id).await;
    assert_eq!(row.cancelled_by.as_deref(), Some("capability-self:echo"));
    assert_eq!(pair(&row), ("cancelled", "capability"));

    let t = mark_ended(&pool, p, "sys").await;
    assert!(task::cancel_task_system(&pool, t.id, "agent_start_failed")
        .await
        .unwrap());
    let row = stored(&pool, t.id).await;
    assert_eq!(pair(&row), ("other", "system"));

    // The deadline.
    let t = mark_ended(&pool, p, "late").await;
    sqlx::query("UPDATE task SET deadline_at = now() - interval '1 second' WHERE id = $1")
        .bind(t.id.0)
        .execute(&pool)
        .await
        .unwrap();
    task::timeout_overdue(&pool, 10).await.unwrap();
    let row = stored(&pool, t.id).await;
    assert_eq!(row.status.as_str(), "timed_out");
    assert_eq!(pair(&row), ("deadline", "system"));

    // The conversation delete trigger.
    let t = running_task(&pool, p, "c-gone", "gone").await;
    sqlx::query("DELETE FROM conversation WHERE id = $1")
        .bind(t.conversation_id.unwrap())
        .execute(&pool)
        .await
        .unwrap();
    let row = stored(&pool, t.id).await;
    assert_eq!(
        row.cancelled_by.as_deref(),
        Some("system:conversation_deleted")
    );
    assert_eq!(pair(&row), ("conversation_deleted", "user"));

    // Born cancelled: quota, anonymous, and the running-task cap.
    for (reason, ext) in [("quota", "bq"), ("anonymous", "ba")] {
        let row = create_task_row(&pool, p, "chan-1", "c1", "echo", ext, Some(reason)).await;
        assert_eq!(row.status.as_str(), "cancelled");
        assert_eq!(pair(&row), ("refused", "system"), "{reason}");
    }
    let held = mark_ended(&pool, p, "held").await;
    let conv = kubeclaw_store::conversation::load_or_create_conversation(&pool, "chan-1", "c1")
        .await
        .unwrap();
    let _ = held;
    let limited = task::create_task(
        &pool,
        &NewTask {
            scope_from: None,
            budget: None,
            max_running_per_principal: 1,
            chain_depth: 0,
            source: "capability",
            id: None,
            global_cap: None,
            capability: "echo",
            external_id: "over-cap",
            principal: p,
            channel_instance: "chan-1",
            conversation_ref: "c1",
            conversation_id: conv.0,
            origin_turn_id: "turn-0",
            description: "over the cap",
            deadline_seconds: 3600,
            refuse: None,
            origin_tool: None,
            parent: None,
        },
    )
    .await
    .unwrap();
    let CreateOutcome::Refused { row, .. } = limited else {
        panic!("{limited:?}")
    };
    assert_eq!(row.cancel_reason.as_deref(), Some("task_limit"));
    assert_eq!(pair(&row), ("refused", "system"));
}

#[tokio::test]
async fn the_removed_capability_writers_map_to_the_operator() {
    let (pool, _g, p) = world().await;
    let removed = mark_ended(&pool, p, "gone-cap").await;
    sqlx::query("DELETE FROM capability_manifest WHERE name = 'echo'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        task::cancel_removed_capabilities(&pool, 10).await.unwrap(),
        1
    );
    let row = stored(&pool, removed.id).await;
    assert_eq!(row.cancel_reason.as_deref(), Some("capability_removed"));
    assert_eq!(pair(&row), ("capability_removed", "operator"));

    seed_capability_with_uses(
        &pool,
        "echo",
        "http://echo.test/mcp",
        json!({"tasks": true}),
    )
    .await;
    let undeclared = mark_ended(&pool, p, "no-tasks").await;
    sqlx::query("UPDATE capability_manifest SET uses = '{}'::jsonb WHERE name = 'echo'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        task::cancel_removed_capabilities(&pool, 10).await.unwrap(),
        1
    );
    let row = stored(&pool, undeclared.id).await;
    assert_eq!(row.cancel_reason.as_deref(), Some("tasks_undeclared"));
    assert_eq!(pair(&row), ("tasks_undeclared", "operator"));
}

#[tokio::test]
async fn the_erase_writers_are_recognised_as_erased() {
    let (pool, _g, p) = world().await;
    let actor = insert_user(&pool, "operator").await;
    // The self-erase cancel (`cancel_task_for_erase` with the erase's `via`).
    let t = mark_ended(&pool, p, "self-erased").await;
    task::cancel_task_for_erase(&pool, t.id, p, "self")
        .await
        .unwrap();
    let row = stored(&pool, t.id).await;
    assert!(row.cancelled_by.as_deref().unwrap().starts_with("self:"));
    assert!(is_erased(&row));
    // The operator erase's cancel is `admin:` (a notified row), so only the scrubbed conversation marks it.
    let t = mark_ended(&pool, p, "admin-erased").await;
    task::cancel_task_for_erase(&pool, t.id, actor, "admin")
        .await
        .unwrap();
    assert!(!is_erased(&stored(&pool, t.id).await));
    // The direct update the principal erase writes for a row still running when its transaction runs.
    let t = mark_ended(&pool, p, "straggler").await;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(p.0)
        .execute(&pool)
        .await
        .unwrap();
    kubeclaw_store::principal_erase::erase_principal_rows(&pool, p.0, actor, "admin")
        .await
        .unwrap();
    let row = stored(&pool, t.id).await;
    assert_eq!(row.cancelled_by.as_deref(), Some("system:principal_erased"));
    assert!(is_erased(&row));
}

/// The store's not-erased predicate is the same rule as `is_erased`: every combination of the markers, and rows produced by the
/// real erase writers, are listed by `own_list` if and only if `is_erased` says they are not erased.
#[tokio::test]
async fn the_list_predicate_agrees_with_is_erased() {
    let (pool, _g, p) = world().await;
    let actor = insert_user(&pool, "operator").await;
    let by = [
        None,
        Some("user:x"),
        Some("system:principal_erased"),
        Some("self:abc"),
        Some("self:"),
        Some("selfish"),
        Some("system:other"),
    ];
    let refs = ["c1", "erased:principal", "erased:principalx"];
    let mut ids = Vec::new();
    for (i, b) in by.iter().enumerate() {
        for (j, r) in refs.iter().enumerate() {
            let t = mark_ended(&pool, p, &format!("m{i}-{j}")).await;
            sqlx::query(
                "UPDATE task SET cancelled_by = $2, conversation_ref = $3, \
                 status = CASE WHEN $2::text IS NULL THEN status ELSE 'cancelled' END, \
                 ended_at = CASE WHEN $2::text IS NULL THEN NULL ELSE now() END WHERE id = $1",
            )
            .bind(t.id.0)
            .bind(b)
            .bind(r)
            .execute(&pool)
            .await
            .unwrap();
            ids.push(t.id);
        }
    }
    // Rows written by the real erase writers: a self-erase cancel, and the principal erase's direct update and scrub.
    let t = mark_ended(&pool, p, "self-erased").await;
    task::cancel_task_for_erase(&pool, t.id, p, "self")
        .await
        .unwrap();
    assert!(is_erased(&stored(&pool, t.id).await));
    ids.push(t.id);
    let victim = insert_user(&pool, "victim").await;
    let t = running_task(&pool, victim, "c9", "victim-task").await;
    ids.push(t.id);
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(victim.0)
        .execute(&pool)
        .await
        .unwrap();
    kubeclaw_store::principal_erase::erase_principal_rows(&pool, victim.0, actor, "admin")
        .await
        .unwrap();
    assert!(is_erased(&stored(&pool, t.id).await));

    let listed: std::collections::HashSet<_> = task::own_list(&pool, "echo", None, None, 500)
        .await
        .unwrap()
        .into_iter()
        .map(|v| v.id)
        .collect();
    let (mut kept, mut dropped) = (0, 0);
    for id in ids {
        let row = stored(&pool, id).await;
        let in_sql: i64 = sqlx::query_scalar(&format!(
            "SELECT count(*) FROM task WHERE id = $1 AND {}",
            task::NOT_ERASED_SQL
        ))
        .bind(id.0)
        .fetch_one(&pool)
        .await
        .unwrap();
        let want = !is_erased(&row);
        assert_eq!(
            in_sql == 1,
            want,
            "{:?} {:?}",
            row.cancelled_by,
            row.conversation_ref
        );
        assert_eq!(
            listed.contains(&id),
            want,
            "{:?} {:?}",
            row.cancelled_by,
            row.conversation_ref
        );
        if want {
            kept += 1;
        } else {
            dropped += 1;
        }
    }
    assert!(kept > 0 && dropped > 0);
}

#[tokio::test]
async fn a_users_own_cancel_is_tool() {
    let (pool, _g, p) = world().await;
    let t = mark_ended(&pool, p, "mine").await;
    task::cancel_owned_task(&pool, p, "chan-1", "c1", t.id)
        .await
        .unwrap();
    let by = stored(&pool, t.id).await.cancelled_by.unwrap();
    assert_eq!(by, format!("tool:{}", p.0));
    assert!(!by.starts_with("self:"));
}

// ---------- `self:` is written only by self-erase ----------

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            rust_files(&p, out);
        } else if p.extension().is_some_and(|e| e == "rs") {
            out.push(p);
        }
    }
}

/// `src` with comments blanked and the part from the first `#[cfg(test)]` on dropped; string literals are kept (they are what is searched).
fn code_with_strings(src: &str) -> String {
    let b: Vec<char> = src.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < b.len() {
        let (c, n) = (b[i], b.get(i + 1).copied());
        if c == '/' && n == Some('/') {
            while i < b.len() && b[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && n == Some('*') {
            let mut depth = 0;
            while i < b.len() {
                if b[i] == '/' && b.get(i + 1) == Some(&'*') {
                    depth += 1;
                    i += 2;
                } else if b[i] == '*' && b.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
        } else if c == '"' {
            out.push(c);
            i += 1;
            while i < b.len() && b[i] != '"' {
                if b[i] == '\\' && i + 1 < b.len() {
                    out.push(b[i]);
                    i += 1;
                }
                out.push(b[i]);
                i += 1;
            }
            out.push('"');
            i += 1;
        } else if c == '\'' {
            // A char literal (`'x'`, `'\n'`) is skipped; a lifetime is kept.
            if n == Some('\\') {
                i += 2;
                while i < b.len() && b[i] != '\'' {
                    i += 1;
                }
                i += 1;
            } else if b.get(i + 2) == Some(&'\'') {
                i += 3;
            } else {
                out.push(c);
                i += 1;
            }
        } else {
            out.push(c);
            i += 1;
        }
    }
    match out.find("#[cfg(test)]") {
        Some(at) => out[..at].to_string(),
        None => out,
    }
}

/// The functions whose last argument (`via`) becomes the `<via>:<actor>` prefix of `cancelled_by`.
const VIA_CANCELS: [&str; 2] = ["cancel_task_as", "cancel_task_for_erase"];

/// The last argument of every `<name>(` call in `code` (the definition is not a call).
fn cancel_call_last_args(code: &str, name: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut from = 0;
    let open = format!("{name}(");
    while let Some(at) = code[from..].find(&open) {
        let start = from + at;
        from = start + open.len();
        if code[..start].trim_end().ends_with("fn") {
            continue;
        }
        let mut depth = 1;
        let mut end = from;
        for (k, ch) in code[from..].char_indices() {
            match ch {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        end = from + k;
                        break;
                    }
                }
                _ => {}
            }
        }
        let args = code[from..end].trim().trim_end_matches(',');
        // The last argument at depth 0.
        let mut depth = 0;
        let mut last_start = 0;
        for (k, ch) in args.char_indices() {
            match ch {
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' => depth -= 1,
                ',' if depth == 0 => last_start = k + 1,
                _ => {}
            }
        }
        found.push(
            args[last_start..]
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(""),
        );
    }
    found
}

/// Producers of the `self` prefix in `files` (path, code): a `cancel_task_as` or `cancel_task_for_erase` call whose `via` is not a
/// known one, and `"self:` literals.
fn self_findings(files: &[(String, String)]) -> Vec<String> {
    let mut out = Vec::new();
    for (path, code) in files {
        for name in VIA_CANCELS {
            for last in cancel_call_last_args(code, name) {
                if !matches!(last.as_str(), "actor.via()" | "\"api\"" | "\"admin\"") {
                    out.push(format!("{path}: {name} called with {last}"));
                }
            }
        }
        if code.contains("\"self:") || code.contains("'self:") {
            out.push(format!("{path}: a self: literal"));
        }
    }
    out
}

fn read_sources() -> Vec<(String, String)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut paths = Vec::new();
    rust_files(&root.join("src"), &mut paths);
    rust_files(&root.join("../store/src"), &mut paths);
    paths
        .iter()
        .map(|p| {
            let rel = p
                .strip_prefix(root)
                .unwrap_or(p)
                .to_string_lossy()
                .replace("../", "");
            (rel, code_with_strings(&std::fs::read_to_string(p).unwrap()))
        })
        .collect()
}

/// The list's not-erased predicate reads the prefix in SQL: exactly its text is removed from the task store's source before the scan,
/// so any other `self:` literal in that file (where the task writers live) is still a finding.
fn without_the_list_predicate(files: Vec<(String, String)>) -> Vec<(String, String)> {
    files
        .into_iter()
        .map(|(p, c)| {
            let c = if p == "store/src/task.rs" {
                c.replace(task::NOT_ERASED_SQL, "")
            } else {
                c
            };
            (p, c)
        })
        .collect()
}

#[test]
fn self_is_written_only_by_self_erase() {
    let files = without_the_list_predicate(read_sources());
    assert!(files.len() > 100, "the scan must see the sources");
    let mut findings = self_findings(&files);
    // The one allowed literal site left is the reader of the prefix (`is_erased`).
    findings.retain(|f| !f.starts_with("src/task/cap_notice.rs: a self: literal"));
    assert!(findings.is_empty(), "{findings:#?}");
    // The erase path is the one producer: it passes the actor's `via()` to `cancel_task_for_erase` (which writes no event).
    let erase = files
        .iter()
        .find(|(p, _)| p == "src/principal_erase.rs")
        .unwrap();
    assert!(erase.1.contains("EraseActor::SelfErase(_) => \"self\""));
    assert_eq!(
        cancel_call_last_args(&erase.1, "cancel_task_for_erase"),
        ["actor.via()"]
    );
    assert!(cancel_call_last_args(&erase.1, "cancel_task_as").is_empty());
}

#[test]
fn the_list_predicate_is_the_only_exempt_self_literal_in_the_task_store() {
    let src = |extra: &str| {
        vec![(
            "store/src/task.rs".to_string(),
            code_with_strings(&format!(
                "const P: &str = \"{}\"; fn f() {{ {extra} }}",
                task::NOT_ERASED_SQL
            )),
        )]
    };
    assert!(self_findings(&without_the_list_predicate(src(""))).is_empty());
    let findings = self_findings(&without_the_list_predicate(src("let s = \"self:abc\";")));
    assert!(
        findings.iter().any(|f| f.contains("a self: literal")),
        "{findings:?}"
    );
    // control: without the removal the constant alone is a finding
    assert!(!self_findings(&src("")).is_empty());
}

#[test]
fn the_self_scan_catches_another_producer() {
    let bad = vec![(
        "x.rs".to_string(),
        code_with_strings("fn f() { task::cancel_task_as(&pool, id, who, \"self\").await; let s = \"self:abc\"; }"),
    )];
    let findings = self_findings(&bad);
    assert!(
        findings
            .iter()
            .any(|f| f.contains("cancel_task_as called with \"self\"")),
        "{findings:?}"
    );
    let bad = vec![(
        "z.rs".to_string(),
        code_with_strings(
            "fn h() { task::cancel_task_for_erase(&pool, id, who, \"self\").await; }",
        ),
    )];
    assert_eq!(
        self_findings(&bad),
        ["z.rs: cancel_task_for_erase called with \"self\""]
    );
    assert!(
        findings.iter().any(|f| f.contains("a self: literal")),
        "{findings:?}"
    );
    // A comment mentioning it is not a producer; the allowed callers are not findings.
    let ok = vec![(
        "y.rs".to_string(),
        code_with_strings("// cancel_task_as(a, b, c, \"self\")\nfn g() { cancel_task_as(p, i, a, actor.via()); cancel_task_as(p, i, a, \"api\") }"),
    )];
    assert!(self_findings(&ok).is_empty());
    let _ = (EndReason::Other, Actor::System);
}

// e2e/tests/audit_export.rs
//
// Data governance part B (docs/specs/2026-12-01-v2-data-governance.md section 7): `kubeclaw-admin audit export` against the real
// coordinator and database. The test causes one audit row itself (it disables a fresh user through the admin API), then pulls the
// stream with the real CLI and checks: every stdout line parses as the list route's row JSON, ids ascend strictly, the row the test
// caused is present, `--after-id` resumes after it, the stderr summary names the last id, and the export's own start row
// (`audit:export`) exists. The export serves only rows older than the 5 s prefix cutoff, so the test polls instead of asserting at once.
//
// Needs a cluster from `cd e2e && ./cluster-up.sh`. Run with `--test-threads=1`.
mod support;

use std::time::Duration;

use anyhow::{ensure, Context, Result};
use serde_json::Value;
use support::*;

const ADMIN_USER: &str = "e2e-governance-admin";
const ADMIN_PW: &str = "governance-admin-pw-e2e";

struct Cleanup {
    username: String,
}
impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = psql_scalar(&format!(
            "DELETE FROM \"user\" WHERE username = '{}'",
            self.username
        ));
    }
}

/// `kubeclaw-admin audit export <args>`: the parsed NDJSON rows and the stderr summary. An export that fails is an error.
fn export(session: &AdminSession, args: &[&str]) -> Result<(Vec<Value>, String)> {
    let mut full = vec!["audit", "export"];
    full.extend_from_slice(args);
    full.extend(["--token", &session.token]);
    let (ok, out, err) = run_admin_cli(&session.binary, &session.addr, &full, None)?;
    ensure!(ok, "kubeclaw-admin audit export {args:?} failed: {err}");
    let mut rows = Vec::new();
    for line in out.lines().filter(|l| !l.trim().is_empty()) {
        rows.push(
            serde_json::from_str::<Value>(line)
                .with_context(|| format!("an export line was not JSON: {line}"))?,
        );
    }
    Ok((rows, err))
}

fn ids(rows: &[Value]) -> Vec<i64> {
    rows.iter()
        .map(|r| r["id"].as_i64().expect("every row has a numeric id"))
        .collect()
}

#[test]
fn audit_export_streams_ndjson_a_row_the_test_caused_and_resumes_after_id() -> Result<()> {
    let session = admin_session(ADMIN_USER, ADMIN_PW)?;
    let pid = std::process::id();
    let subject = format!("e2e-export-{pid}");
    let _cleanup = Cleanup {
        username: subject.clone(),
    };
    // The database's clock (not this host's) bounds the window: a minute before the action.
    let since = psql_scalar("SELECT to_char((now() - interval '1 minute') AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')")?;

    psql_scalar(&format!(
        "INSERT INTO \"user\" (username, status) VALUES ('{subject}', 'active')"
    ))?;
    let (ok, _o, err) = run_admin_cli(
        &session.binary,
        &session.addr,
        &["user", "disable", &subject, "--token", &session.token],
        None,
    )?;
    ensure!(ok, "user disable failed: {err}");
    let resource = format!("user:{subject}");

    // Poll: the row is served once it is older than the 5 s prefix cutoff.
    let (rows, summary) = wait_until(
        "the disable audit row to appear in the export",
        Duration::from_secs(90),
        Duration::from_secs(2),
        || {
            let (rows, summary) = export(&session, &["--since", &since, "--resource", &resource])?;
            Ok((!rows.is_empty()).then_some((rows, summary)))
        },
        || "no row yet (the export serves only rows older than 5 s)".to_string(),
    )?;
    assert_eq!(rows.len(), 1, "exactly the one disable row: {rows:?}");
    let row = &rows[0];
    assert_eq!(row["resource"], resource);
    assert_eq!(row["verb"], "admin");
    assert_eq!(row["reason"], "disable");
    // The admin status route audits with `via` NULL (only the erase, export and self-erase rows carry a via).
    assert!(row["via"].is_null(), "the disable row has no via: {row}");
    let target = row["id"].as_i64().unwrap();
    assert!(
        summary.contains(&format!("exported 1 rows, last id {target}")),
        "stderr summary: {summary}"
    );

    // A wider pull: ascending ids, every line a full row, the target inside it, nothing newer than the cutoff.
    let (all, summary) = export(&session, &["--since", &since])?;
    let all_ids = ids(&all);
    assert!(
        all_ids.windows(2).all(|w| w[0] < w[1]),
        "ids ascend strictly: {all_ids:?}"
    );
    assert!(
        all_ids.contains(&target),
        "the row the test caused is in the window: {all_ids:?}"
    );
    for r in &all {
        for field in [
            "id",
            "resource",
            "verb",
            "verdict",
            "reason",
            "via",
            "created_at",
        ] {
            assert!(r.get(field).is_some(), "row lacks {field}: {r}");
        }
    }
    let last = *all_ids.last().unwrap();
    assert!(
        summary.contains(&format!("exported {} rows, last id {last}", all.len())),
        "stderr summary: {summary}"
    );

    // `--after-id` resumes strictly after the given id: the previous id returns the target first, the target itself returns nothing.
    let (from_prev, _) = export(
        &session,
        &[
            "--since",
            &since,
            "--resource",
            &resource,
            "--after-id",
            &(target - 1).to_string(),
        ],
    )?;
    assert_eq!(ids(&from_prev), vec![target]);
    let (after, summary) = export(
        &session,
        &[
            "--since",
            &since,
            "--resource",
            &resource,
            "--after-id",
            &target.to_string(),
        ],
    )?;
    assert!(after.is_empty(), "nothing after the target: {after:?}");
    assert!(summary.contains("exported 0 rows"), "{summary}");

    // The export's own audit row: written when each export starts; visible once older than the cutoff.
    let own = wait_until(
        "the export's own start row",
        Duration::from_secs(30),
        Duration::from_secs(2),
        || {
            let (rows, _) = export(&session, &["--since", &since, "--resource", "audit:export"])?;
            Ok((!rows.is_empty()).then_some(rows))
        },
        || "none yet".to_string(),
    )?;
    let r = &own[0];
    assert_eq!(r["verb"], "read");
    assert_eq!(r["via"], "admin");
    assert!(
        r["reason"]
            .as_str()
            .is_some_and(|s| s.starts_with("audit export started:")),
        "the start row names the filters: {r}"
    );
    Ok(())
}

#[test]
fn audit_export_rejects_a_bad_filter_before_streaming() -> Result<()> {
    let session = admin_session(ADMIN_USER, ADMIN_PW)?;
    let err = export(&session, &["--verdict", "maybe"]).expect_err("an invalid verdict is a 400");
    assert!(format!("{err:#}").contains("audit export"), "{err:#}");
    Ok(())
}

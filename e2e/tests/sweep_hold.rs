// e2e/tests/sweep_hold.rs
//
// Data governance part D (docs/specs/2026-12-01-v2-data-governance.md section 9): the control plane of the post-restore orphan sweep
// hold, against the real database and the real managed-volumes cluster (`KUBECLAW_VOLUMES=true`). `restore.sh` writes the marker row
// when it restores a dump; the test inserts one with `kubectl exec ... psql` exactly as the restore would, then drives the real CLI:
// `volume orphans list` shows `held: true`, `volume orphans release --expected-orphans` with a wrong count is refused (the hold stays),
// with the right count it releases, and the list then shows `held: false`. Cleanup removes the marker row.
//
// NOT covered here: that the sweep keeps an orphan PVC while held and deletes it after the release. A real orphan cannot be aged past
// the 10-minute grace (and a test-only knob is deliberately not added), so deletion-while-held and deletion-after-release are
// integration tests with the fake runner (crates/coordinator/tests/volume_sweep_hold.rs). The gauge `kubeclaw_volume_orphan_sweep_held`
// is not scraped here either (the metrics port is policy-restricted; e2e/tests/retention.rs shows the labelled-pod scrape).
//
// Needs a cluster from `cd e2e && ./cluster-up.sh`. Run with `--test-threads=1`.
mod support;

use anyhow::{ensure, Result};
use serde_json::Value;
use support::*;

const ADMIN_USER: &str = "e2e-governance-admin";
const ADMIN_PW: &str = "governance-admin-pw-e2e";

struct Marker {
    dump: String,
}
impl Drop for Marker {
    fn drop(&mut self) {
        let _ = psql_scalar(&format!(
            "DELETE FROM kubeclaw_restore WHERE dump = '{}'",
            self.dump
        ));
    }
}

fn list(session: &AdminSession) -> Result<Value> {
    session.json(&["volume", "orphans", "list"]).map_err(|e| {
        anyhow::anyhow!(
            "PRECONDITION: `volume orphans list` failed ({e:#}): the cluster needs the managed-volumes component and the coordinator image of \
             this branch (`bash e2e/build-images.sh`, `kubectl --context kubeclaw-e2e apply -k e2e/manifests`)"
        )
    })
}

#[test]
fn a_restore_marker_holds_the_orphan_sweep_until_the_operator_releases_it() -> Result<()> {
    let session = admin_session(ADMIN_USER, ADMIN_PW)?;
    let dump = format!("e2e-sweep-hold-{}", std::process::id());
    // A killed earlier run's leftovers first, then the guard for this one.
    psql_scalar("DELETE FROM kubeclaw_restore WHERE dump LIKE 'e2e-sweep-hold-%'")?;
    // The hold is decided by the NEWEST marker row, so deleting ours at cleanup would revive an older unreleased one: refuse to
    // start (a skip, not a failure) when the newest remaining row is a live hold.
    if psql_scalar("SELECT COALESCE((SELECT released_at IS NULL FROM kubeclaw_restore ORDER BY id DESC LIMIT 1), false)")? == "t" {
        eprintln!(
            "SKIPPED a_restore_marker_holds_the_orphan_sweep_until_the_operator_releases_it: the cluster already has an unreleased \
             restore marker (a real hold); release it with `volume orphans release` first so this test's cleanup cannot revive it"
        );
        return Ok(());
    }
    let _marker = Marker { dump: dump.clone() };

    let before = list(&session)?;
    assert!(before["orphans"].is_array(), "{before}");

    // The restore's marker row (spec 9.1): the newest row is unreleased, so the hold is on.
    let id = psql_scalar(&format!(
        "WITH i AS (INSERT INTO kubeclaw_restore (dump) VALUES ('{dump}') RETURNING id) SELECT id FROM i"
    ))?;
    ensure!(!id.is_empty(), "the marker insert returned no id");
    let held = list(&session)?;
    assert_eq!(held["held"], true, "{held}");
    assert_eq!(held["dump"], dump.as_str(), "{held}");
    assert!(held["restored_at"].is_string(), "{held}");
    let n = held["orphans"].as_array().map(Vec::len).unwrap_or(0);

    // A wrong expected count is refused and releases nothing.
    let wrong = (n + 1000).to_string();
    let (ok, _out, err) = run_admin_cli(
        &session.binary,
        &session.addr,
        &[
            "volume",
            "orphans",
            "release",
            "--expected-orphans",
            &wrong,
            "--token",
            &session.token,
        ],
        None,
    )?;
    assert!(!ok, "a wrong --expected-orphans must be refused");
    assert!(err.contains("conflict"), "a 409 orphans_changed: {err}");
    assert_eq!(
        psql_scalar(&format!(
            "SELECT released_at IS NULL FROM kubeclaw_restore WHERE id = {id}"
        ))?,
        "t"
    );
    assert_eq!(list(&session)?["held"], true);

    // The right count releases (retry once: an orphan can age past the grace between the list and the release).
    let mut released = None;
    for _ in 0..3 {
        let n = list(&session)?["orphans"]
            .as_array()
            .map(Vec::len)
            .unwrap_or(0)
            .to_string();
        let (ok, out, err) = run_admin_cli(
            &session.binary,
            &session.addr,
            &[
                "volume",
                "orphans",
                "release",
                "--expected-orphans",
                &n,
                "--token",
                &session.token,
            ],
            None,
        )?;
        if ok {
            released = Some(serde_json::from_str::<Value>(&out)?);
            break;
        }
        ensure!(
            err.contains("conflict"),
            "the release failed for another reason: {err}"
        );
    }
    let released = released
        .ok_or_else(|| anyhow::anyhow!("the release never matched the live orphan count"))?;
    assert_eq!(released["released"], true, "{released}");

    let after = list(&session)?;
    assert_eq!(after["held"], false, "{after}");
    assert_eq!(
        psql_scalar(&format!(
            "SELECT released_at IS NOT NULL FROM kubeclaw_restore WHERE id = {id}"
        ))?,
        "t"
    );
    assert!(
        psql_scalar("SELECT count(*) FROM authz_audit WHERE resource = 'volume-orphans:release' AND via = 'admin' AND reason LIKE 'restore hold released: expected_orphans=%' AND created_at > now() - interval '5 minutes'")?
            .parse::<i64>()?
            >= 1,
        "the release wrote its audit row"
    );

    // Nothing is held any more: a second release is a 409 no_hold.
    let (ok, _out, err) = run_admin_cli(
        &session.binary,
        &session.addr,
        &[
            "volume",
            "orphans",
            "release",
            "--expected-orphans",
            "0",
            "--token",
            &session.token,
        ],
        None,
    )?;
    assert!(
        !ok && err.contains("conflict"),
        "no hold left to release: {err}"
    );
    Ok(())
}

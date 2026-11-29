//! e2e for the Postgres safety net (docs/specs/2026-11-29-v2-postgres-safety-net.md, P2/P3/P10): one dump written by the opt-in
//! `postgres-backup` component's CronJob (run on demand with `kubectl create job --from=cronjob/...`) and one restore of it, by the
//! hand-applied `deploy/reference/postgres-restore-job.yaml`, into a SCRATCH database. The live `kubeclaw` database is only ever
//! read; restoring over a live database is covered by `scripts/tests/postgres_backup_test.sh`.
//!
//! Non-disruptive on the shared cluster: only the component's four objects are applied (PVC, ConfigMap, CronJob, NetworkPolicy), and
//! the test removes them again, with the Jobs it created and the scratch database, even when it panics (Drop guard, and a sweep at
//! the start for what a killed run left behind). The coordinator is not touched. Everything the test applies carries the label
//! `kubeclaw.io/e2e-test=postgres-backup` and cleanup deletes by that label only; the test refuses to start (before deleting or
//! applying anything) if one of the four names already exists in the namespace without the label, i.e. a real component.
//!
//! Notes:
//! * The component is rendered with `kubectl kustomize` through a temporary overlay that sets `namespace:` to the harness namespace
//!   (the enabling overlay must set one) and shrinks the claim request to 1Gi. The e2e profile is minikube with its default
//!   hostPath storage class, which does not enforce sizes, so 20Gi would bind too; 1Gi only avoids asking for more than needed.
//! * The scripts connect by `POSTGRES_SERVICE_HOST`. The e2e Postgres Service has a pinned ClusterIP
//!   (e2e/manifests/postgres-clusterip-patch.yaml); the kubelet injects that address, so the default works unchanged.
//! * Cilium enforces `postgres-maintenance-egress` only on the fixture cluster. Where policy is not enforced the test still passes:
//!   it never asserts a denial. Where it is enforced, the first Job may start before the policy is programmed and fail to connect,
//!   so the backup is attempted twice (a second Job, not a retry inside the first).
//! * The scratch database is created, inspected and dropped with `kubectl exec` into the Postgres pod (a pod exec is not a
//!   NetworkPolicy path and needs no extra objects); the labelled path is exercised by the backup and restore Jobs themselves.
//!
//! Needs a cluster. Run with `--test-threads=1` like the other cluster files.
mod support;

use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use support::*;

const SCRATCH_DB: &str = "kubeclaw_restore_check";
const COMPONENT_OBJECTS: [(&str, &str); 4] = [
    ("cronjob", "postgres-backup"),
    ("configmap", "postgres-backup-scripts"),
    ("networkpolicy", "postgres-maintenance-egress"),
    ("persistentvolumeclaim", "postgres-backup"),
];
/// Everything this test applies or creates carries this label, and cleanup deletes by it (never by a bare object name, which
/// could belong to a real backup component installed in the same namespace).
const E2E_LABEL: &str = "kubeclaw.io/e2e-test";
const E2E_LABEL_VALUE: &str = "postgres-backup";
const JOB_BUDGET: Duration = Duration::from_secs(180);

fn repo_root() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .canonicalize()
        .expect("repo root")
}

/// Names of the Jobs one run creates; known up front so the guard can delete them whatever happened.
struct Names {
    backups: [String; 2],
    restore: String,
}

fn names(run: &str) -> Names {
    Names {
        backups: [format!("pgbk-{run}-1"), format!("pgbk-{run}-2")],
        restore: format!("pgrs-{run}"),
    }
}

/// Removes everything this test creates; idempotent, never panics. Only labelled objects are deleted (plus the Jobs, whose names
/// are unique to this run).
fn cleanup(n: &Names) {
    let del = |args: &[&str]| {
        let _ = kubectl_cmd()
            .args(["-n", NAMESPACE, "delete"])
            .args(args)
            .args(["--ignore-not-found", "--wait=true", "--timeout=90s"])
            .output();
    };
    for job in n.backups.iter().chain(std::iter::once(&n.restore)) {
        del(&["job", job]);
    }
    let selector = format!("{E2E_LABEL}={E2E_LABEL_VALUE}");
    del(&[
        "job,cronjob,configmap,networkpolicy,persistentvolumeclaim",
        "-l",
        &selector,
    ]);
    if let Err(e) = psql_scalar(&format!(
        "DROP DATABASE IF EXISTS {SCRATCH_DB} WITH (FORCE)"
    )) {
        eprintln!("postgres_backup cleanup: dropping {SCRATCH_DB} failed: {e:#}");
    }
}

/// Fails fast, before anything is applied or deleted, if an object the test would create or overwrite already exists in the
/// namespace without this test's label: that is a real backup component, and its dumps are not ours to touch.
fn refuse_foreign_component() -> Result<()> {
    for (kind, name) in COMPONENT_OBJECTS {
        let out = kubectl_cmd()
            .args(["-n", NAMESPACE, "get", kind, name, "--ignore-not-found", "-o", "json"])
            .output()
            .context("spawning kubectl get")?;
        anyhow::ensure!(
            out.status.success(),
            "kubectl get {kind} {name} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let text = String::from_utf8_lossy(&out.stdout);
        if text.trim().is_empty() {
            continue;
        }
        let v: serde_json::Value = serde_json::from_str(&text)?;
        anyhow::ensure!(
            v["metadata"]["labels"][E2E_LABEL] == E2E_LABEL_VALUE,
            "{kind} {name} already exists in namespace {NAMESPACE} without the label {E2E_LABEL}={E2E_LABEL_VALUE}: it belongs to a real \
             postgres-backup component, not to a leftover of this test. Refusing to run: the test would overwrite it, and deleting its \
             claim would delete real dumps. Point the harness at a namespace without the component."
        );
    }
    Ok(())
}

struct Guard(Names);
impl Drop for Guard {
    fn drop(&mut self) {
        cleanup(&self.0);
    }
}

/// The component's four objects for the harness namespace, with the claim shrunk to 1Gi.
fn render_component() -> Result<String> {
    let id = format!("render-pg-backup-{}", std::process::id());
    let dir = repo_root().join("e2e/target").join(&id);
    std::fs::create_dir_all(&dir)?;
    let kustomization = format!(
        "namespace: {NAMESPACE}\ncomponents:\n  - ../../../deploy/components/postgres-backup\nlabels:\n  - pairs:\n      {E2E_LABEL}: {E2E_LABEL_VALUE}\npatches:\n  - target: {{kind: PersistentVolumeClaim, name: postgres-backup}}\n    patch: |-\n      apiVersion: v1\n      kind: PersistentVolumeClaim\n      metadata:\n        name: postgres-backup\n      spec:\n        resources:\n          requests:\n            storage: 1Gi\n"
    );
    std::fs::write(dir.join("kustomization.yaml"), kustomization)?;
    let out = kubectl_cmd()
        .args(["kustomize", &format!("e2e/target/{id}")])
        .current_dir(repo_root())
        .output()
        .context("spawning kubectl kustomize")?;
    let _ = std::fs::remove_file(dir.join("kustomization.yaml"));
    let _ = std::fs::remove_dir(&dir);
    if !out.status.success() {
        bail!(
            "kubectl kustomize failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let rendered = String::from_utf8(out.stdout)?;
    for (kind, name) in COMPONENT_OBJECTS {
        let kind_line = format!(
            "\nkind: {}\n",
            match kind {
                "cronjob" => "CronJob",
                "configmap" => "ConfigMap",
                "networkpolicy" => "NetworkPolicy",
                _ => "PersistentVolumeClaim",
            }
        );
        anyhow::ensure!(
            rendered
                .split("\n---\n")
                .any(|d| format!("\n{d}").contains(&kind_line)
                    && d.contains(&format!("\n  name: {name}\n"))
                    && d.contains(&format!("\n    {E2E_LABEL}: {E2E_LABEL_VALUE}\n"))),
            "the rendered component lacks {kind} {name} (with the {E2E_LABEL} label)"
        );
    }
    Ok(rendered)
}

enum Outcome {
    Succeeded,
    Failed,
}

fn wait_for_job(name: &str, budget: Duration) -> Result<Outcome> {
    wait_until(
        &format!("job {name} to finish"),
        budget,
        Duration::from_secs(3),
        || {
            let json = kubectl(&["-n", NAMESPACE, "get", "job", name, "-o", "json"])?;
            let v: serde_json::Value = serde_json::from_str(&json)?;
            if v["status"]["succeeded"].as_i64().unwrap_or(0) >= 1 {
                return Ok(Some(Outcome::Succeeded));
            }
            let failed = v["status"]["conditions"].as_array().is_some_and(|c| {
                c.iter()
                    .any(|c| c["type"] == "Failed" && c["status"] == "True")
            });
            Ok(failed.then_some(Outcome::Failed))
        },
        || {
            kubectl(&[
                "-n",
                NAMESPACE,
                "get",
                "job,pod",
                "-l",
                &format!("job-name={name}"),
                "-o",
                "wide",
            ])
            .unwrap_or_default()
        },
    )
}

fn job_log(name: &str) -> String {
    kubectl(&[
        "-n",
        NAMESPACE,
        "logs",
        "-l",
        &format!("job-name={name}"),
        "--tail=60",
        "--all-containers",
    ])
    .unwrap_or_else(|e| format!("(no log: {e:#})"))
}

/// One scalar from `db` through the Postgres pod.
fn psql_in(db: &str, sql: &str) -> Result<String> {
    let pod = kubectl(&[
        "-n",
        NAMESPACE,
        "get",
        "pod",
        "-l",
        "app=postgres",
        "-o",
        "jsonpath={.items[0].metadata.name}",
    ])?;
    let pod = pod.trim();
    if pod.is_empty() {
        bail!("no postgres pod in {NAMESPACE}");
    }
    Ok(kubectl(&[
        "-n", NAMESPACE, "exec", pod, "--", "psql", "-U", "kubeclaw", "-d", db, "-tAc", sql,
    ])?
    .trim()
    .to_string())
}

/// The restore Job of the reference manifest with a unique name, `BACKUP_FILE` and the scratch database set, as JSON for apply.
fn restore_job_json(job: &str, file: &str) -> Result<String> {
    let text =
        std::fs::read_to_string(repo_root().join("deploy/reference/postgres-restore-job.yaml"))?;
    let mut v: serde_json::Value = serde_yaml::from_str(&text)?;
    // serde_yaml reads YAML 1.2, kubectl YAML 1.1 (`0444` is an octal integer only to kubectl): the manifest writes defaultMode in
    // decimal, and this fails here, not at the apiserver, if a field ever changes type.
    check_k8s_field_types(&v).context("deploy/reference/postgres-restore-job.yaml re-typed by serde_yaml")?;
    v["metadata"]["name"] = job.into();
    v["metadata"]["labels"][E2E_LABEL] = E2E_LABEL_VALUE.into();
    let env = v["spec"]["template"]["spec"]["containers"][0]["env"]
        .as_array_mut()
        .ok_or_else(|| anyhow!("restore Job has no env"))?;
    let mut set = (false, false);
    for e in env.iter_mut() {
        match e["name"].as_str() {
            Some("BACKUP_FILE") => {
                e["value"] = file.into();
                set.0 = true;
            }
            Some("PGDATABASE") => {
                e["value"] = SCRATCH_DB.into();
                set.1 = true;
            }
            _ => {}
        }
    }
    anyhow::ensure!(
        set == (true, true),
        "the restore Job lacks a BACKUP_FILE or PGDATABASE entry"
    );
    Ok(serde_json::to_string(&v)?)
}

#[test]
fn a_scheduled_backup_can_be_run_and_restored_into_a_scratch_database() -> Result<()> {
    ensure_control_plane()?;
    let run = format!(
        "{}{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs()
            % 100_000
    );
    let n = names(&run);
    refuse_foreign_component()?; // before anything is deleted or applied
    cleanup(&n); // what an earlier, killed run left behind (labelled objects only)
    let _guard = Guard(names(&run));

    // The component's four objects (and nothing else).
    kubectl_apply_in(NAMESPACE, &render_component()?)?;

    // A dump from the CronJob's own template. Twice at most: the first Job can start before Cilium has programmed the policy.
    let mut dump = None;
    for job in &n.backups {
        kubectl(&[
            "-n",
            NAMESPACE,
            "create",
            "job",
            job,
            "--from=cronjob/postgres-backup",
        ])?;
        kubectl(&[
            "-n",
            NAMESPACE,
            "label",
            "job",
            job,
            &format!("{E2E_LABEL}={E2E_LABEL_VALUE}"),
        ])?;
        match wait_for_job(job, JOB_BUDGET)? {
            Outcome::Succeeded => {
                let log = job_log(job);
                eprintln!("{job}: {}", log.lines().last().unwrap_or(""));
                dump = Some(
                    log.lines()
                        .find_map(|l| l.strip_prefix("backup: done "))
                        .and_then(|rest| rest.split_whitespace().next())
                        .ok_or_else(|| anyhow!("no `backup: done <file>` line in the log:\n{log}"))?
                        .to_string(),
                );
                break;
            }
            Outcome::Failed => eprintln!("backup job {job} failed; log:\n{}", job_log(job)),
        }
    }
    let dump = dump.ok_or_else(|| anyhow!("neither backup Job succeeded (logs above)"))?;
    assert!(
        dump.starts_with("kubeclaw-") && dump.ends_with(".dump"),
        "unexpected dump name {dump}"
    );

    // A scratch database, then the restore Job into it.
    psql_scalar(&format!(
        "DROP DATABASE IF EXISTS {SCRATCH_DB} WITH (FORCE)"
    ))?;
    psql_scalar(&format!("CREATE DATABASE {SCRATCH_DB}"))?;
    kubectl_apply_in(NAMESPACE, &restore_job_json(&n.restore, &dump)?)?;
    match wait_for_job(&n.restore, JOB_BUDGET)? {
        Outcome::Succeeded => {}
        Outcome::Failed => bail!("restore Job failed:\n{}", job_log(&n.restore)),
    }
    let log = job_log(&n.restore);
    assert!(
        log.contains("restore: restore complete"),
        "restore log: {log}"
    );
    assert!(
        log.contains("migrations applied, latest version"),
        "restore log: {log}"
    );

    // The scratch database equals the live one where the live one is quiescent, and has the schema.
    let probe = "SELECT count(*) || ' ' || max(version) FROM _sqlx_migrations";
    let live = psql_in("kubeclaw", probe)?;
    let scratch = psql_in(SCRATCH_DB, probe)?;
    assert!(
        !live.starts_with("0 "),
        "the live database reports no migrations: {live:?}"
    );
    assert_eq!(
        scratch, live,
        "migration count and latest version of the restored copy"
    );
    assert_eq!(
        psql_in(SCRATCH_DB, "SELECT to_regclass('public.task') IS NOT NULL")?,
        "t",
        "the task table must exist in the restored copy"
    );
    // The exact restore replaces schema public, which drops and recreates the pgcrypto extension the first migration made.
    assert_eq!(
        psql_in(
            SCRATCH_DB,
            "SELECT count(*) FROM pg_extension WHERE extname = 'pgcrypto'"
        )?,
        "1",
        "pgcrypto must exist in the restored copy"
    );

    // `_guard` drops the scratch database, the Jobs and the component's objects.
    Ok(())
}

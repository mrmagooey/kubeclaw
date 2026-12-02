//! e2e for the Postgres safety net (docs/specs/2026-11-29-v2-postgres-safety-net.md, P2/P3/P10): one dump written by the opt-in
//! `postgres-backup` component's CronJob (run on demand with `kubectl create job --from=cronjob/...`) and one restore of it, by the
//! hand-applied `deploy/reference/postgres-restore-job.yaml`, into a SCRATCH database. The always-run test never touches the live
//! `kubeclaw` database beyond reading it. ONE opt-in test, `restoring_a_dump_over_the_live_database_brings_the_coordinator_back`
//! (docs/specs/2026-12-02-v2-governance-docs-tests.md section 10), restores a dump OVER the live database: it is `#[ignore]` and
//! skipped unless `KUBECLAW_E2E_RESTORE_LIVE=1`, is not in the gate, and is destructive for the shard (see its own doc). The script
//! level restore checks are in `scripts/tests/postgres_backup_test.sh`.
//!
//! Non-disruptive on the shared cluster: only the component's four objects are applied (PVC, ConfigMap, CronJob, NetworkPolicy), and
//! the test removes them again, with the Jobs it created and the scratch database, even when it panics (Drop guard, and a sweep at
//! the start for what a killed run left behind). The coordinator is not touched (the live test below is the one exception).
//! Everything the test applies carries the label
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
    /// The live restore Job and its guard's retry Job (the opt-in test only).
    live: [String; 2],
}

fn names(run: &str) -> Names {
    Names {
        backups: [format!("pgbk-{run}-1"), format!("pgbk-{run}-2")],
        restore: format!("pgrs-{run}"),
        live: [format!("pgrl-{run}"), format!("pgrl-{run}-retry")],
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
    for job in n.backups.iter().chain([&n.restore]).chain(n.live.iter()) {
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

/// The restore Job of the reference manifest with a unique name, `BACKUP_FILE` and the target `database` set, as JSON for apply.
fn restore_job_json(job: &str, file: &str, database: &str) -> Result<String> {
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
                e["value"] = database.into();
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

/// A dump from the CronJob's own template, by the component's Job; returns the dump's file name. Twice at most: the first Job can
/// start before Cilium has programmed the policy.
fn take_dump(n: &Names) -> Result<String> {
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
    dump.ok_or_else(|| anyhow!("neither backup Job succeeded (logs above)"))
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

    let dump = take_dump(&n)?;
    assert!(
        dump.starts_with("kubeclaw-") && dump.ends_with(".dump"),
        "unexpected dump name {dump}"
    );

    // A scratch database, then the restore Job into it.
    psql_scalar(&format!(
        "DROP DATABASE IF EXISTS {SCRATCH_DB} WITH (FORCE)"
    ))?;
    psql_scalar(&format!("CREATE DATABASE {SCRATCH_DB}"))?;
    kubectl_apply_in(NAMESPACE, &restore_job_json(&n.restore, &dump, SCRATCH_DB)?)?;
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

const LIVE_ENV: &str = "KUBECLAW_E2E_RESTORE_LIVE";
const LIVE_INSTANCE: &str = "pgrestore-e2e-http";
const LIVE_USER: &str = "pgrestore-e2e-user";
const REFRESH_HINT: &str = "the shard needs `e2e/cluster-refresh.sh --reset-db` (the live database was restored over, and the fixture rows the \
     tests seeded may be gone with it)";

fn scale_coordinator(replicas: u32) -> Result<()> {
    kubectl(&[
        "-n",
        NAMESPACE,
        "scale",
        "deployment/coordinator",
        &format!("--replicas={replicas}"),
    ])
    .map(|_| ())
}

/// Waits until the coordinator has no pod at all (a terminating pod still holds its database connections).
fn wait_no_coordinator_pod() -> Result<()> {
    wait_until(
        "the coordinator pods to be gone",
        Duration::from_secs(180),
        Duration::from_secs(2),
        || {
            let out = kubectl(&["-n", NAMESPACE, "get", "pod", "-l", "app=coordinator", "-o", "name"])?;
            Ok(out.trim().is_empty().then_some(()))
        },
        || kubectl(&["-n", NAMESPACE, "get", "pod", "-l", "app=coordinator"]).unwrap_or_default(),
    )
}

/// Waits for the coordinator Deployment to be Ready and for `GET /readyz` (port 9001) to answer 200 through the API server's pod proxy.
fn wait_coordinator_ready() -> Result<()> {
    anyhow::ensure!(
        wait_for_deployment("coordinator", Duration::from_secs(300)) == RolloutOutcome::Ready,
        "deployment/coordinator did not become Ready after the scale up"
    );
    wait_until(
        "GET /readyz to answer",
        Duration::from_secs(120),
        Duration::from_secs(2),
        || {
            let pod = kubectl(&[
                "-n", NAMESPACE, "get", "pod", "-l", "app=coordinator", "-o",
                "jsonpath={.items[0].metadata.name}",
            ])?;
            let pod = pod.trim();
            if pod.is_empty() {
                return Ok(None);
            }
            let path = format!("/api/v1/namespaces/{NAMESPACE}/pods/{pod}:9001/proxy/readyz");
            Ok(kubectl(&["get", "--raw", &path]).ok().filter(|b| b.trim() == "ok").map(|_| ()))
        },
        || "GET /readyz did not return ok".to_string(),
    )
}

/// What the live test must undo: set up in order, so the Drop knows how far the run got.
struct LiveGuard {
    names: Names,
    dump: Option<String>,
    /// The coordinator Deployment's replica count before the test scaled it to 0 (read from the cluster; the main path and this guard
    /// both scale back to exactly this number, not to a hardcoded 1).
    original_replicas: u32,
    scaled_down: bool,
    restored: bool,
    finished: bool,
}

impl Drop for LiveGuard {
    fn drop(&mut self) {
        if self.finished {
            cleanup(&self.names);
            return;
        }
        eprintln!("postgres_backup live restore FAILED; trying to recover");
        if let Some(dump) = self.dump.clone().filter(|_| self.scaled_down && !self.restored) {
            // The restore is all-or-nothing: restore.sh feeds pg_restore's script to psql inside ONE explicit BEGIN ... COMMIT (the COMMIT
            // is written only after pg_restore exited 0, and the script checks the restored database is a KubeClaw one before it), so a
            // Job that failed or was killed left the database as it was, and one that committed is replaced by the same dump again.
            // Re-applying the same dump is therefore safe whether the first Job ran, failed or never started.
            let _ = kubectl(&["-n", NAMESPACE, "delete", "job", &self.names.live[0], "--ignore-not-found", "--wait=true"]);
            let retry = restore_job_json(&self.names.live[1], &dump, "kubeclaw")
                .and_then(|j| kubectl_apply_in(NAMESPACE, &j));
            match retry.and_then(|_| wait_for_job(&self.names.live[1], JOB_BUDGET)) {
                Ok(Outcome::Succeeded) => eprintln!("guard: the dump {dump} was re-applied"),
                Ok(Outcome::Failed) => eprintln!("guard: re-applying {dump} failed:\n{}", job_log(&self.names.live[1])),
                Err(e) => eprintln!("guard: re-applying {dump} failed: {e:#}"),
            }
        }
        if self.scaled_down {
            if let Err(e) = scale_coordinator(self.original_replicas) {
                eprintln!("guard: scaling the coordinator back failed: {e:#}");
            }
        }
        cleanup(&self.names);
        eprintln!("{REFRESH_HINT}");
    }
}

/// Opt-in, destructive for the shard: restores a dump over the LIVE `kubeclaw` database and checks the coordinator comes back.
/// `#[ignore]`, and a no-op (a loud SKIPPED line, then it passes) unless `KUBECLAW_E2E_RESTORE_LIVE=1`. Run it with `--ignored` ALONE
/// (it must not share a run with the always-run test, which uses the same Jobs and component objects, and `--ignored` selects only the
/// ignored tests), on a shard nothing else uses (the gate is not running), then refresh the shard:
///
/// ```text
/// cd e2e && KUBECLAW_E2E_RESTORE_LIVE=1 cargo test --test postgres_backup -- --ignored --nocapture --test-threads=1
/// e2e/cluster-refresh.sh --reset-db
/// ```
///
/// Database clients: `deploy/base/coordinator.yaml` is the only manifest under `deploy/base` and `e2e/manifests` that holds
/// `KUBECLAW_DATABASE_URL`, so scaling the coordinator to 0 leaves no other session on the database (the restore Job refuses to run
/// while there is one). Steps: the shard is quiescent (no turn queued or running, no task running or pending delivery, else
/// `HARNESS_BROKEN`); the component is applied and its CronJob suspended; a fixture user is seeded (it must survive the restore);
/// a dump is taken; the coordinator goes to 0; the reference restore Job runs against `kubeclaw`; the coordinator goes back to its recorded replica count;
/// `/readyz` answers; the restore marker holds the orphan-PVC sweep (asserted, not released: the shard is refreshed after); a chat turn is
/// answered. A failure prints that the shard needs `e2e/cluster-refresh.sh`; the guard re-applies the same dump and scales back.
#[test]
#[ignore = "destructive for the shard: set KUBECLAW_E2E_RESTORE_LIVE=1 and pass --ignored"]
fn restoring_a_dump_over_the_live_database_brings_the_coordinator_back() -> Result<()> {
    if std::env::var(LIVE_ENV).as_deref() != Ok("1") {
        eprintln!(
            "\n*** SKIPPED: restoring_a_dump_over_the_live_database_brings_the_coordinator_back did NOT run: set {LIVE_ENV}=1 to restore a dump over the live database of this shard (destructive). This pass proves nothing about live restore. ***\n"
        );
        return Ok(());
    }
    let (ring, _) = adopt_or_bring_up()?;
    drop(ring);
    let run = format!(
        "{}{}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs() % 100_000
    );
    refuse_foreign_component()?;
    cleanup(&names(&run));
    let mut guard = LiveGuard {
        names: names(&run),
        dump: None,
        original_replicas: 1,
        scaled_down: false,
        restored: false,
        finished: false,
    };
    let result = live_restore(&mut guard);
    match &result {
        Ok(()) => guard.finished = true,
        Err(e) => eprintln!("postgres_backup live restore: {e:#}\n{REFRESH_HINT}"),
    }
    result
}

fn live_restore(g: &mut LiveGuard) -> Result<()> {
    // Quiescence: nothing may be in flight when the database is replaced.
    wait_until(
        "the shard to be quiescent",
        Duration::from_secs(120),
        Duration::from_secs(3),
        || {
            let busy = psql_scalar(
                "SELECT (SELECT count(*) FROM turn WHERE state IN ('queued', 'running')) \
                 + (SELECT count(*) FROM task WHERE status = 'running' OR delivery_status = 'pending')",
            )?;
            Ok((busy.trim() == "0").then_some(()))
        },
        || "a turn or task is still running or pending delivery".to_string(),
    )
    .map_err(|e| anyhow!("HARNESS_BROKEN: not quiescent, nothing else may run on this shard: {e:#}"))?;

    // The only database client is the coordinator; any other Deployment holding the URL must be paused too.
    for (kind, name) in [("deployment", "coordinator")] {
        kubectl(&["-n", NAMESPACE, "get", kind, name])
            .map_err(|e| anyhow!("HARNESS_BROKEN: {kind}/{name} does not exist: {e:#}"))?;
    }

    // The component, with its CronJob suspended for the duration (this test takes the dump itself).
    kubectl_apply_in(NAMESPACE, &render_component()?)?;
    kubectl(&[
        "-n", NAMESPACE, "patch", "cronjob", "postgres-backup", "-p", r#"{"spec":{"suspend":true}}"#,
    ])?;

    // A fixture user and channel instance that exist at dump time, so they come back with the restore.
    let credential = seed_e2e_fixture(LIVE_INSTANCE, LIVE_USER, &[], &[])?;
    let credential_file = std::env::temp_dir().join(format!("kubeclaw-e2e-pgrestore-credential-{}", std::process::id()));
    std::fs::write(&credential_file, credential)?;

    // a. the dump
    let dump = take_dump(&g.names)?;
    eprintln!("live restore: dump {dump}");
    g.dump = Some(dump.clone());

    // b. the coordinator to 0 (its replica count is recorded first; both the main path and the guard scale back to that number)
    let replicas = kubectl(&["-n", NAMESPACE, "get", "deployment", "coordinator", "-o", "jsonpath={.spec.replicas}"])?;
    g.original_replicas = replicas
        .trim()
        .parse()
        .with_context(|| format!("deployment/coordinator spec.replicas is not a number: {replicas:?}"))?;
    anyhow::ensure!(
        g.original_replicas >= 1,
        "HARNESS_BROKEN: deployment/coordinator is at 0 replicas (an earlier aborted run?); scale it to 1 or run e2e/cluster-refresh.sh first"
    );
    g.scaled_down = true;
    scale_coordinator(0)?;
    wait_no_coordinator_pod()?;

    // c. the reference restore Job against the live database
    kubectl_apply_in(NAMESPACE, &restore_job_json(&g.names.live[0], &dump, "kubeclaw")?)?;
    match wait_for_job(&g.names.live[0], JOB_BUDGET)? {
        Outcome::Succeeded => g.restored = true,
        Outcome::Failed => bail!("live restore Job failed:\n{}", job_log(&g.names.live[0])),
    }
    let log = job_log(&g.names.live[0]);
    anyhow::ensure!(log.contains("restore: restore complete"), "restore log: {log}");

    // d. the coordinator back, ready, and a chat turn
    scale_coordinator(g.original_replicas)?;
    g.scaled_down = false;
    wait_coordinator_ready()?;
    anyhow::ensure!(
        psql_scalar("SELECT count(*) FROM kubeclaw_restore WHERE released_at IS NULL")?.trim() != "0",
        "the restore marker is missing or released: the orphan-PVC sweep is not held"
    );
    let channel_binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start(
        &channel_binary,
        &format!("http://127.0.0.1:{}", coord_pf.local_port),
        LIVE_INSTANCE,
        &credential_file,
    )?;
    let resp = reqwest::blocking::Client::new()
        .post(format!("http://{}/message", adapter.http_addr))
        .json(&serde_json::json!({
            "user": "e2e-user",
            "conversation": "conv-pgrestore-e2e",
            "text": "hello",
            "idempotency_key": "pgrestore-e2e-turn-1"
        }))
        .timeout(Duration::from_secs(60))
        .send()
        .context("POST /message after the restore failed")?;
    anyhow::ensure!(resp.status().is_success(), "channel-http returned {}", resp.status());
    let events = parse_sse_events(&resp.text()?);
    let done = events.last().cloned().ok_or_else(|| anyhow!("no SSE events after the restore"))?;
    anyhow::ensure!(
        done["error"].is_null() && done["text"].as_str() == Some("echo: hello"),
        "the first turn after the restore was not answered: {done:#?}"
    );
    let _ = std::fs::remove_file(&credential_file);
    eprintln!("live restore OK: {REFRESH_HINT}");
    Ok(())
}

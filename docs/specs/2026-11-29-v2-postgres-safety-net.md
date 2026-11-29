# v2 Postgres safety net

Status: approved r2 (auto-develop; coherent at round 2, r2 notes applied). Cycle 4 of the 2026-11-29 architectural-review
programme (integration branch `programme/arch-review`).

## 1. Request

User, verbatim: "Deliver all the architectural fixes using auto-develop, then fix all the docs, then sequentially fix the
partial and absent status scenarios". Finding addressed: "Postgres holds everything and has no safety net. It is a
single-pod Deployment holding all state ... There is no backup tooling, and migrations are forward-only, so rollback means
restoring a backup the docs never explain how to take." and the default RollingUpdate strategy on an RWO volume.

Constraints: existing installs on the production overlay keep their `postgres-data` claim with no data migration; opt-in
components; least-privilege NetworkPolicies; non-root pods with read-only root filesystems; digest-pinned images.

## 2. Decision log

| # | Question | Chosen | Why | Conf. |
|---|---|---|---|---|
| P1 | Workload kind | Keep the Deployment and add `strategy: {type: Recreate}` in `deploy/base/postgres.yaml`. No StatefulSet: it would rename the volume claim and force existing installs to move data, with no gain at one replica. INSTALL states that a change to the Postgres pod template stops the database for the restart; the coordinator is unready meanwhile and recovers by itself. | Removes the stalled-rollout hazard with zero migration | high |
| P2 | Backup tooling | Opt-in component `deploy/components/postgres-backup`, for the bundled Postgres only. PVC `postgres-backup` (20Gi, RWO); a plain fixed-name ConfigMap `postgres-backup-scripts` with `backup.sh` and `restore.sh`; CronJob `postgres-backup` (`17 2 * * *`, `concurrencyPolicy: Forbid`, history limits 3 and 3, `activeDeadlineSeconds: 3600`, `backoffLimit: 1`, `restartPolicy: Never`) in the same digest-pinned image as the Postgres Deployment. Pod: uid, gid and fsGroup 70, non-root, read-only root filesystem, all capabilities dropped, seccomp RuntimeDefault, no service-account token, emptyDir at `/tmp`, `HOME=/tmp`, labels `kubeclaw.io/postgres-client: "true"` and `kubeclaw.io/postgres-maintenance: "true"`. Connection by `PGHOST` (default the injected `POSTGRES_SERVICE_HOST`), `PGPORT`, `PGUSER`, `PGDATABASE`, `PGPASSWORD` from `postgres-credentials`. `backup.sh`: `pg_dump --format=custom` to `kubeclaw-<UTC timestamp>.dump.partial` on the claim; `pg_restore --list` must succeed and list `_sqlx_migrations`; atomic rename to `.dump`; keep the newest `BACKUP_KEEP` (default 7) files matching `kubeclaw-*.dump`, delete older ones and stale partial files; nothing is deleted when the new dump failed. No object-storage upload. | A consistent logical backup that includes blobs; smallest tooling that makes rollback real | medium |
| P3 | Restore | `deploy/reference/postgres-restore-job.yaml`, applied by hand, with the same hardening, labels and scripts. Env `BACKUP_FILE` (required; must match `kubeclaw-*.dump` and exist), optional `PGDATABASE` and `FORCE`. `restore.sh` refuses to run while `pg_stat_activity` shows other client sessions on the target database (`pid <> pg_backend_pid()`), unless `FORCE=1`; then `pg_restore --clean --if-exists --no-owner --exit-on-error --single-transaction`. The target database must exist. The guard is a safety net, not a lock: the procedure scales the coordinator to 0 first. The coordinator started afterwards must be the same version as, or newer than, the one that wrote the dump. | Makes the documented rollback executable and hard to misuse | medium |
| P4 | Upgrade order | INSTALL "Upgrading": pre-upgrade backup from the CronJob, record the running image, apply, the coordinator restarts and migrates, verify; rollback is that dump plus the recorded image. | Forward-only migrations need a restore point | high |
| P5 | Other state | INSTALL lists the non-database state with export commands and states, from the code, what each mismatch causes. Anything not established from the code is recorded as not verified in the notes and left out of the doc. | A dump is not a full backup; claims must be verified | medium |
| P6 | External Postgres and HA | Docs only: the bundled Postgres has no replication or point-in-time recovery; for either, point `database-url` at an external PostgreSQL 15 or newer and delete the bundled objects in the overlay (example shown and render-tested). The backup component does not apply there. | Replication is a separate product decision | medium |
| P7 | Sizing | Claim sizes unchanged; INSTALL gives sizing guidance for the data and backup claims, WAL headroom for a restore, and the deadline for large databases. | Guidance only | medium |
| P8 | Connectivity | No DNS. NetworkPolicy `postgres-maintenance-egress` selects `kubeclaw.io/postgres-maintenance: "true"` and has one rule: TCP 5432 to `app: postgres`. The scripts fail clearly when `PGHOST` is empty. | Least privilege; no dependency on pinned resolver addresses | medium |
| P9 | Limits stated | One consistent snapshot that holds a long transaction; size and time scale with blobs; no point-in-time recovery; `pg_restore --list` proves the archive is readable, not that data is intact; the in-cluster claim is not an off-site copy; RWO means a manual job, a reader pod and a scheduled run can block each other. | Honest about the safety net | high |
| P10 | Tests | Render: `Recreate` in every overlay; base has none of the component's objects; the component adds exactly its objects with the security fields, labels, image equality, single egress rule and no `dnsConfig`; composes with single-namespace; the restore manifest's references match the component's names; the external-Postgres example renders as a full overlay. Script tests against a throwaway Postgres. e2e: one dump from the CronJob and a restore into a scratch database on the shared cluster; restoring over a live database is covered by the script tests only. | Manifests, script logic and a real round trip | medium |
| P11 | Docs | INSTALL "Backup and restore" and "Upgrading"; the undocumented-backup sentence corrected; Postgres minimum 15 stated consistently; CHANGELOG; PROJECT-STATE. | The tooling is only useful if documented | high |

## 3. Round notes

Round 1 (not coherent): no base policy reaches cluster DNS; the component was silently useless with an external Postgres;
keyring claims unverified. Round 2 (coherent): no DNS, bundled-only stated, verification required; notes applied: own-session
exclusion, fixed ConfigMap name, RWO collisions, limits of `--list`, full-overlay render of the example.

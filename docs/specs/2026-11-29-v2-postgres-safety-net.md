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
| P3 | Restore | `deploy/reference/postgres-restore-job.yaml`, applied by hand, with the same hardening, labels and scripts. Env `BACKUP_FILE` (required; must match `kubeclaw-*.dump` and exist), optional `PGDATABASE` and `FORCE`. `restore.sh` refuses to run while `pg_stat_activity` shows other client sessions on the target database (`pid <> pg_backend_pid()`), unless `FORCE=1`; then an EXACT, all-or-nothing restore (see 4.3): one transaction that runs `DROP SCHEMA public CASCADE`, recreates `public` with the standard owner, grants and comment, and loads `pg_restore --no-owner -f -` through `psql`. The target database must exist and have no schema other than `public`. The backup mount of the Job is `readOnly`. The guard is a safety net, not a lock: the procedure scales the coordinator to 0 first. The coordinator started afterwards must be the same version as, or newer than, the one that wrote the dump. | Makes the documented rollback executable and hard to misuse | medium |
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

## 4. Implementation notes

### 4.1 P5 verification (read from the code on 2026-11-29; only VERIFIED statements may appear in INSTALL)

1. **Keyring and the database.** VERIFIED: nothing in the database is encrypted with, or bound to, the keyring. There is no key-id, ciphertext or
   nonce column in any migration (grep of `crates/store/migrations` for kid, ciphertext, nonce, encrypt, signature, jwt finds only the
   `oidc_jwt` verification names). Tokens are Ed25519-signed JWTs whose header carries the signer's `kid`; verification looks the `kid` up
   in the loaded ring and fails closed on an unknown `kid` or a bad signature (`crates/broker/src/token.rs` `KeyRing::decoding_key`, ~1211-1229;
   `verify_*`). `kubeclaw-broker init-keyring` writes a fresh ring with active kid `k1` (`crates/broker/src/bin/kubeclaw-broker.rs:410-424`), so a new
   ring reuses the kid `k1` with a different key: old tokens fail on signature, not on kid. The tokens are not stored in the database; the
   coordinator mints per-turn, per-Job and per-call tokens when it needs them (`jobs/k8s.rs:2234`, `turn/*`, `gateway/exchange.rs`), whereas the
   long-lived ones are minted by an operator call and handed out: the capability service token (`admin/service_token_routes.rs`, default 30 days,
   max 90) and the channel token (`admin/channel_token_routes.rs`). So after a restore with a DIFFERENT keyring: every outstanding token
   stops verifying; the per-turn kind is re-minted by the next turn, the service and channel tokens need an operator action (mint again; the
   service-token route has a rotate variant). This is the consequence of the code paths, not an observed e2e result. Reverse (keyring kept,
   database older): signatures still verify. What the database contributes to acceptance is checked per call: `user.token_epoch` against the
   token's `epoch` claim (`gateway/mod.rs:866-880, 930`), see item 5 for the consequence.
   NOT VERIFIED: that a coordinator/broker pair running with different rings behaves identically to one with a missing ring; INSTALL does not claim it.
2. **Secret backends vs `secret_meta`.** The VALUE never touches Postgres (`crates/store/src/secret_meta.rs` header): the table records owner, key, mode
   (`managed`/`external`), the external pointer, a version and who wrote it. Managed values live in Kubernetes Secrets named `kcs-<hex16 of sha256(owner,key)>` in a fixed
   namespace (`broker/src/secrets/mod.rs:216`, `kubernetes.rs:40`), or in Vault. VERIFIED consequence A (backend value with no restored row): the service reaper
   (`coordinator/src/secrets/lifecycle.rs:~190-250`) starts from `secret_meta` rows and `service` rows, so it never looks for a backend value that has no row;
   nothing in that code deletes it and nothing there reads it. VERIFIED B (value restored in the backend, row missing from the restored database): a per-user service with no `secret_meta` row resolves as `NotKeyed` and a shared
   service with no row is left out (`secrets/resolve.rs:160-165, 230-234`), so the user or operator must store the secret again; storing writes the row and overwrites the stale value.
   NOT VERIFIED: what a user sees when a row is restored but its backend value was deleted since the dump (the read happens in the broker at use; no code path
   was traced), and an external pointer to a deleted Vault path; INSTALL does not describe either.
3. **`broker-credentials` and `broker-catalog`.** VERIFIED: `broker-catalog` (`deploy/base/broker.yaml:5-14`) is the catalog JSON; `broker-credentials` is the file-backend
   Secret that catalog entries point at (INSTALL "broker-credentials"). The database names catalog entries in two places: `channel_manifest.allowed_entries`
   (migration 0020) and `capability_manifest.upstream.credential` (migration 0066). VERIFIED: a channel-token mint is refused with "entries unknown to the
   current catalog" when an allowed entry is missing (`admin/channel_token_routes.rs:~92-103`). NOT VERIFIED: what a capability call does when its
   `upstream.credential` entry is missing; INSTALL says to keep the catalog in step with the database and does not describe the failure.
4. **Managed volumes.** VERIFIED (`coordinator/src/task/volume_sweep.rs:~207-270`, spec V11): the sweep deletes a PVC named `kc-vol-<12 hex>` that carries the volume-id label,
   has no owner reference, is no class's `claim`, has NO `managed_volume` row with that id and is older than 10 minutes. So after a restore to a dump older than a
   volume, that volume's PVC (created since the dump) is deleted by the sweep as an orphan, DATA INCLUDED. The sweep runs even with the feature off when RBAC
   allows. Rows whose PVC no longer exists: the sweep steps are lapsed leases, idle rows, `erasing` rows and orphan PVCs (`volume_sweep.rs:113-290`); none compares `ready`
   rows with the cluster, so nothing reconciles them. NOT VERIFIED: what a Job does that mounts the missing claim (the code creates a PVC only for a row born in
   the same call, `turn/volume.rs:640-690`); INSTALL does not describe it.
5. **In-flight and stale state.** VERIFIED: pending, non-parked approvals are set to `cancelled` / `coordinator_restart` at startup (`store/src/approval_request.rs:215-231`;
   parked rows stay). Schedules: `due_schedules` selects `next_fire_at <= now` and `advance_next_fire_at` moves a fired cron past `now` or sets a one-shot to
   `infinity` (`store/src/schedule.rs:236-247, 373-415`); a restored table has the `next_fire_at` of the dump, so a schedule that fired since the dump is due at the first
   scheduler tick: a cron schedule fires once (not once per missed slot, because the advance is past `now`), a one-shot that already ran fires again.
   `inbound_seen` (migration 0015, `store/src/inbound.rs`) is a primary-key gate: dedupe keys recorded since the dump are lost, so an at-least-once channel that
   redelivers an event older than the dump's `inbound_seen` could start a second turn (the channel's redelivery behaviour was NOT VERIFIED here). Revocation state
   lives in the database and is rolled back with it: `user.token_epoch` (a service token with `epoch` below the row's is refused; a restore to a lower epoch makes tokens
   revoked since the dump acceptable again until they expire) and `admin_api_key.revoked_at` (migration 0042). Overdue running tasks are timed out by the task sweeper (`task/sweep.rs`
   header). NOT VERIFIED: what becomes of Jobs and pods of tasks the restored database no longer knows about.

### 4.2 Findings that change the text in the plan

- Migration 0001 runs `CREATE EXTENSION IF NOT EXISTS pgcrypto`, so an external Postgres is NOT extension-free: it needs `pgcrypto` (a contrib extension, trusted in
  PostgreSQL 13+, so a role that owns the database can create it; `gen_random_uuid()` itself is built in from 13). INSTALL states this.
- `pg_restore --clean --if-exists` drops only objects present in the archive. Objects that exist in the target but not in the dump (a table of a newer migration)
  survive with their rows while `_sqlx_migrations` goes back, so a newer coordinator would fail re-applying that migration ("already exists"). Superseded by 4.3.

### 4.3 The restore is exact and single-transaction (verified in docker with the real migrations, 2026-11-29)

Command shape (`restore.sh`): `{ BEGIN; SET client_min_messages = warning; DROP SCHEMA IF EXISTS public CASCADE; CREATE SCHEMA public; ALTER SCHEMA public OWNER TO pg_database_owner; GRANT USAGE ON SCHEMA public TO PUBLIC; COMMENT ON SCHEMA public IS 'standard public schema'; <pg_restore --no-owner -f - FILE>; COMMIT; \echo restore_committed; } | psql --set ON_ERROR_STOP=1 --quiet`. Why: a plain `--clean` restore cannot make the database equal the dump; replacing the schema can.

- **(i) pgcrypto.** The dump records `CREATE EXTENSION IF NOT EXISTS pgcrypto WITH SCHEMA public`. `DROP SCHEMA public CASCADE` drops the extension too (the NOTICE lists it) and the dump recreates it; `digest()` and `gen_random_uuid()` work afterwards (tested). The bundled role is the bootstrap superuser; not tested with a non-superuser owner.
- **(ii) Other schemas.** A database made by migrations 0001-0090 has only `public` (checked with `pg_namespace`); the migrations create no schema, type, view or sequence outside it. The script refuses a target database or an archive (`pg_restore --list`, `SCHEMA` entries) with any other user schema instead of leaving it behind.
- **(iii) public's owner and ACL.** A new database has owner `pg_database_owner`, ACL `{pg_database_owner=UC/pg_database_owner,=U/pg_database_owner}` and the comment `standard public schema` (PG 15+). A bare `CREATE SCHEMA public` gives the connecting role as owner, no ACL and no comment, which `pg_dump --schema-only` shows as a diff (`COMMENT ON SCHEMA public IS ''`). The preamble restores the three; the tests compare them with a fresh database. A target whose `public` differs triggers a log warning, and is recreated with the standard values.
- **(iv) Status propagation.** No `pipefail`: `COMMIT` is printed only if `pg_restore` exited 0 (else a `DO ... RAISE EXCEPTION` is injected), and the script requires `psql` to exit 0 AND print the marker after `COMMIT`. A stream that ends early is rolled back (psql exits at EOF inside the open transaction; checked by hand), so a truncated archive cannot commit. The test with a truncated archive fails inside a `COPY` and leaves the database byte-for-byte unchanged. Nothing is written to disk.
- **(v) Large `bytea`.** 16 MiB of random `bytea` in `COPY` blocks come back intact.
- **(vi) Locks.** The transaction holds exclusive locks on every dropped table; the coordinator is stopped and the session guard counts sessions on the TARGET database only (a session on another database does not block; tested).
- Rollback proven for real: a database migrated to 0090 restored from a dump taken at 0085 has the schema, `_sqlx_migrations` rows and data of that dump, and migrations 0086-0090 re-apply by hand with the schema of a fresh run.
- Not covered: non-superuser target roles, other PostgreSQL versions than the pinned 16, a cluster run of a rollback. The test compares with a database loaded from the dump, not with the migrated original: Postgres re-deparses some CHECK expressions on load, so the two differ textually.
- **Open follow-up: a post-restore sweep hold.** After restoring an older dump the managed-volume sweep deletes PVCs created since the dump, data included (4.1 item 4). The only switch in the code is the coordinator's `create persistentvolumeclaims` access review (without the managed-volumes RBAC component the sweep's Kubernetes steps are skipped, cached per process); `KUBECLAW_VOLUMES=false` does not stop it. A real hold (for example refusing to orphan-delete after the database went backwards) is not built.

### 4.4 Backup pruning

Only names matching `kubeclaw-YYYYmmddTHHMMSSZ.dump` are counted or pruned; the file written by the run is never pruned; other files are never touched. `BACKUP_TIMESTAMP` is honoured only with `BACKUP_TEST_MODE=1`. The stale-partial `find ... -mmin +120` (see 4.5; first written as +1440) was run in the pinned image (BusyBox 1.37) and works; a failure there is only a warning. `BACKUP_KEEP` must be 1..365 without a leading zero: verified in the image that `$((10-08))` is an "arithmetic syntax error" and `$((10-010))` is 2 (octal), so such values are refused before the dump.

### 4.5 Findings of the cluster run and the review (2026-11-29)

- **YAML typing (found by the e2e run).** The e2e test reads `deploy/reference/postgres-restore-job.yaml` with `serde_yaml` (YAML 1.2), edits it and sends it to `kubectl apply` as JSON. `defaultMode: 0444` is an octal integer to kubectl (YAML 1.1) but not to serde_yaml, so the apiserver got a string: `cannot unmarshal string into ... defaultMode of type int32`. Rule: **`defaultMode` is written in decimal in the new manifests (`292 # 0444`)**, which every parser reads alike. `check_k8s_field_types` (e2e/tests/support) asserts that defaultMode, runAsUser, runAsGroup, fsGroup, backoffLimit and activeDeadlineSeconds are integers, the security booleans are booleans and env values and labels are strings; the e2e test runs it before applying, and `install_render.rs` runs it on both manifests without a cluster. (Quoted env values such as `"5432"` and `"7"` stay strings in both parsers; the manifests use no bare `yes/no/on/off`.) The two older `defaultMode: 0440` in deploy/base are applied by kubectl only and are untouched.
- **Signals.** The scripts are PID 1 and busybox ash defers a trap until the foreground command returns, and pg_dump never gets the TERM, so activeDeadlineSeconds or a pod deletion ended in a SIGKILL after the grace period with the partial file left behind. Now `pg_dump`, `pg_restore --list` and the restore's `psql` pipeline run in the background and the script `wait`s; a TERM/INT trap kills the child and exits 143; the EXIT trap removes this run's partial file. Docker, real image, script as PID 1, pg_dump blocked on a lock held by another session: `docker kill -s TERM` ended the run in about 0.1 s with exit 143, no partial file, the earlier dump intact and no pg_dump session left. Same for the verification step (pg_restore replaced by a sleeping shim) and for a restore killed in the middle of a COPY (a stored generated column that sleeps per row): exit 143 in about 0.1 s and the database byte for byte unchanged.
- **Stale partials.** Removed at the start of a run as well as the end, when not written for over `BACKUP_STALE_PARTIAL_MINUTES` minutes (default 120; a validated setting, added after the final re-review so operators who raise the deadline need not edit the script): the deadline is 3600 s, so a live run's partial is younger than that (its mtime is at least its creation time); 2 h leaves a margin and frees the space for a run that follows an overrun. A manual Job running over 2 hours (a raised deadline) is not protected; the documented rule is that a manual run must not overlap another. The log line prints only when the removal succeeded.
- **Only a KubeClaw dump is restored.** `restore.sh` requires `TABLE public _sqlx_migrations` in `pg_restore --list` before the transaction (the pattern is duplicated in the two scripts, each with a comment pointing at the other) and checks inside the transaction, before COMMIT, that `public._sqlx_migrations` exists and has a row (a `DO` block raising an exception). White-box test: `RESTORE_SKIP_PRECHECK=1`, honoured only with `BACKUP_TEST_MODE=1` (no manifest sets either; the render test asserts it), skips the first check so the second can be shown to abort and roll the DROP SCHEMA back; chosen over testing the SQL separately because it exercises the real script path.
- **Time zone.** INSTALL states Kubernetes 1.22 as the minimum and `CronJob.spec.timeZone` is stable only in 1.27 (beta 1.25), so the field is NOT added. Every place that said "02:17 UTC" now says the schedule runs in the kube-controller-manager's time zone (UTC on most clusters), and INSTALL shows the optional `timeZone: "Etc/UTC"` patch for 1.27+.
- **Resources.** No pod in deploy/ declares requests or limits, so none are added here; INSTALL says so.
- **Deleting the component deletes the claim** (`kubectl apply --prune`, `kubectl delete -k`, reclaim policy Delete): warned in the component header and in INSTALL. Logs of a failed restore may contain row content (COPY CONTEXT lines): INSTALL says to treat them as sensitive and delete the Job.
- **e2e hygiene.** The e2e test labels everything it applies or creates `kubeclaw.io/e2e-test=postgres-backup`, deletes by that label only, and refuses to run if one of the four object names exists in the namespace without it (a real component).

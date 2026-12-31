# v2 run file export: files a call leaves in `/work/out` reach the capability, the user and the operator without passing through the model

Status: approved design, not built. Date 2026-12-30. Base: `main`. Paths are relative to the repository root. One feature: on a warm sandbox, the coordinator empties `/work/out/` immediately before each `kubeclaw/sandbox_exec` command and, after the command, streams the regular files the call left there into an S3-compatible bucket and removes them from the pod; the model sees only metadata (path, size, sha256, export id); the files can then be read, by export id, by the user who owns the call (user API), by an operator (admin API) and, for work a capability started, by that capability (with a file retrieval token it is handed when it starts work), until a retention window after the task, run or turn ends. Every call context exports: agent runs of every kind and live chat turns. The bucket is an optional dependency that the install provides; nothing is shipped in the chart. It adds one migration (provisionally `0133_run_exports.sql`), one executor subcommand, gateway, user and admin routes, a token type, environment variables, metrics, one admin resource (`admin:exports`) and accepted risks (provisionally 618 onward; verify the next free numbers at rebase). There are no current deployments, so no stop release and no rollout handling are designed.

Each decision below is marked by where it came from: **user** (the maintainer decided it, including the resolutions of a builder check), **call** (proposed during design, seen by the maintainer and not corrected, kept as a call), **design** (this document decides it, within what the user and the code leave open). Nothing is left open (section 14).

## 1. Context and request

An integrator runs an analysis engine as a capability. A user's request becomes a capability task; the engine starts background agent runs under it, and those runs work in a task-scoped warm sandbox (`docs/specs/2026-12-23-v2-task-workspaces.md`): they unpack application packages, run scanners and produce artefacts such as scanner reports, rebuilt packages and binaries of up to 256 MiB. The engine needs those files back, to feed its own parsers and disassembly tools. Today no file a run produces can reach anyone: the run result is text, `sandbox_exec` returns stdout and stderr only (lossy UTF-8, about 1 MiB), and the author guide says outright that files out are dropped.

The rejected workaround shows why the bytes must not pass through the model: making the model read a file and retype it as tool arguments costs about 358 MB of base64 for one 256 MiB file, is unreliable (models do not copy megabytes faithfully), costs tokens at the provider and sends the whole file to the model provider. Files of this kind are also often sensitive (customer binaries) and do not belong in model context, logs or the database.

The integrator asked for a model-called tool that pushes a file to an upload URL in the capability's manifest. The maintainer chose a different shape: an automatic move of what a run places in `/work/out/`, held on the coordinator side in an optional S3-compatible bucket, readable afterwards, and available to every call context (capability-started, model-started and foreground runs, and live chat turns), not only capability-started runs.

Acceptance (from the request, kept):
1. A 256 MiB file arrives bit-identical.
2. Another capability, another task or turn sharing the pod, or another user cannot read it.
3. The bytes never enter model context, logs or the database.

## 2. Facts the design rests on (verified in the tree)

- **Workspace identity.** A warm pod is keyed by `(sandbox, principal, conversation, scope task)`; the scope task is `COALESCE(parent_task_id, id)` of a run's task (`crates/store/src/task_budget.rs:62-68` `scope_and_budget_root_of`, resolved once per execution in `crates/coordinator/src/task/agent.rs:98` `resolve_scope_task`). Sibling background runs of one capability task therefore share one pod and one `/work` (TW1, TW2). A foreground child inherits the parent run's scope task; a foreground run started from a live turn has none (TW3). `TurnKind::AgentRun { run, .., scope_task, budget_root }` carries it.
- **`/work`.** An emptyDir (`limits.work_mib`, default 256, clamped by `KUBECLAW_TOOL_SCRATCH_MAX_MIB`) or, on a task pod, a task volume PVC (`crates/coordinator/src/jobs/k8s/spec.rs:349-353`). An emptyDir is lost when the pod is reaped (idle, cancel, failed call); a task pod stops within one warm sweep (`task/warm_sweep.rs:18`, 30 s) of its task ending.
- **Conversation pods are shared.** A sandbox that is not task-scoped has no scope task for its key (`turn/warm_task.rs:37-46` `scope_task`, `turn/warm.rs:158`, `turn/sandbox.rs:697` `task_refusal_for`), so one conversation-scoped warm pod and its `/work` serve the conversation's live turns, its foreground runs and runs of other tasks and capabilities in that conversation, one call at a time. Files a call leaves are visible to the next call, whoever makes it.
- **The busy wait.** `turn/warm_task.rs:15-27` `busy_wait_budget`: a task pod is waited for up to 600 s, a conversation pod up to 30 s, neither beyond the waiting call's own timeout.
- **The warm call path.** `turn/warm.rs:126` `dispatch` claims the row (with a heartbeat), runs `deps.jobs.warm_exec` (`:261`), parses the result line, then `store::release` (`:288`), then `finish` (`:313`) shapes the result and may prefix a restart note (`prefix_note`, `:474`). The claim is the one-call-at-a-time slot: siblings wait up to 600 s for a task pod (TW21). Between `warm_exec` returning and `release`, the call's processes are already dead (the executor kills every descendant at the end of each call, W4, `crates/exec/src/run.rs:297` `kill_adopted`) and no other call can enter the pod.
- **The exec channel.** `jobs/k8s/mod.rs:275` `warm_exec` opens `pods/exec` on `/.kubeclaw/exec line`, writes one JSON line, reads stdout up to a cap (`read_capped`), and never sends stdin EOF (kube-client closes the whole stream on it). The executor's result is one JSON line, `LINE_MAX` 4 MiB, output lossy-decoded (`crates/exec/src/shape.rs:6-7`, `run.rs:30` `OUTPUT_MAX_BYTES` 1 MiB). Its subcommands are `install`, `serve`, `line` and the bare form (`crates/exec/src/main.rs:18-29`); none moves raw bytes. The pods/exec channel itself is binary-safe.
- **RBAC.** `pods/exec` is granted only by the optional `deploy/components/warm-sandboxes` component; without it there are no warm pods at all.
- **Per-call sandboxes.** A non-warm `sandbox_exec` runs a Job whose container has exited when the coordinator reads the result: nothing can be exec'd into it afterwards.
- **Task and run rows.** `task` rows are never deleted: erase scrubs them in place (`crates/store/src/conversation.rs:2102`, `principal_erase.rs:183`). `(source, capability, external_key)` is unique forever (`crates/store/migrations/0030_background_jobs.sql:14`). `agent_run` has `task_id`, `mode`, `started_via`, `ended_at` (`crates/store/migrations/0072_agent.sql:39-63`). A capability's background run's task has the capability's task as its parent, so its scope task is the capability task. `scope_and_budget_root_of` today returns only `(scope task, budget root)`; it is extended here (section 8.1).
- **Run retention deletes outside the erase transaction.** `crates/store/src/retention.rs:146` `prune_agent_runs_batch` deletes terminal `agent_run` rows past the `agent_run` retention and returns the conversations of API-started runs, which the retention loop then deletes outside the conversation erase transaction. Any per-run data must be handled there explicitly.
- **Migrations** live in `crates/store/migrations`; the last is `0132_task_cancel_events.sql`, so the next free number is `0133`.
- **Service-mode task routes.** `gateway/tasks.rs:180` `check_kind_and_via` (own service token only, depth 1, `sub` = `svc:<capability>`), `:225` `admit_caller` (live manifest, declared `uses` flag), `:265` `not_found` (one empty 404 for unknown and foreign ids, probe audited under the caller's own bucket, rate limited). The row is looked up BY `(token capability, external_id)`, so authority is a key, not a check.
- **Run start responses.** `POST /v1/agent-runs` answers `{run_id, status, isError, content}` (foreground, `gateway/agent_runs.rs:414`) or a run view with `202` (background, `gateway/agent_runs_bg.rs:163`); a background start needs the capability's own depth-1 Task token (`agent_runs_bg.rs:335` `admit`). A Task token stops working when its task ends (`401 task_ended`, `gateway/error.rs:376`).
- **Tokens.** The coordinator key ring mints typed tokens with a pinned `aud` per kind (`crates/broker/src/token.rs:43,115,293`; delegations use `aud` `kubeclaw-gateway`). Service-mode delegations carry the service principal's `token_epoch` and are refused when the principal is not `active` (`turn/delegation.rs:118`, `gateway/mod.rs:1295`). Retired signing keys keep verifying tokens they signed, so key rotation is not a revocation mechanism for a long-lived token.
- **Data-out model.** `GET /v1/attachments/:handle` (`gateway/attachments.rs`): permits, authentication, declared `uses`, quota, resolve, audit allow row BEFORE any byte (fail closed), `Cache-Control: no-store`, `X-Content-Type-Options: nosniff`. Blobs are Postgres `BYTEA`, capped 64 MiB, read whole (`blob.rs:166` `MAX_LARGE_READS` 4). No route streams today.
- **Erase.** The conversation erase (also run by conversation retention and self-erase) and the principal erase stop warm pods and mark volumes `erasing` inside their transaction (`conversation.rs:2269-2272`, store `principal_erase.rs:230`) and delete pods and PVCs after commit; sweeps finish the job. The same shape suits bucket objects.
- **Output rules.** Text blocks only; files and binary content are never scanned (risk 398).
- **Coordinator egress** is a static NetworkPolicy (`deploy/base/coordinator.yaml:286` `coordinator-egress`): Postgres, the API server, the broker, capabilities. A bucket needs a rule of its own.
- **Admin listener.** A 30 s whole-request timeout and a 2 MiB body limit at the router (`docs/ADMIN-API.md:99`): a large download needs an exemption.
- **No S3 client** is in `Cargo.lock` today.

## 3. Goals, non-goals and anti-goals

Goals
- A file a call writes under `/work/out/` leaves the pod automatically after the call, intact, with size and sha256, and outlives the task, run or turn for a configured window.
- The bytes go pod to bucket to reader as streams; nothing buffers a whole file.
- The model learns only that the file was exported, and under which id.
- Readers: the user who owns the call, an operator, and the capability that started the work (only for work it started). Nobody else.
- Bounded storage: per-file, per-task, per-user and install-wide caps, and a retention sweep.
- Works with any S3-compatible store; the install chooses and runs it.

Non-goals
- No model-called export tool, no upload to a URL the capability names, no push to the capability's own pod or volume.
- No export from per-call (non-warm) sandboxes (their container has exited before the coordinator could read `/work/out`; export needs a warm sandbox), and none of files outside `/work/out`.
- No reading of exports through delegated access grants (`/v1/delegated/*`); no delete by users.
- No in-place editing, versioning or sharing of exports; no presigned bucket URLs; no range reads.
- No notification per export: readers list.
- No bundled object store in the chart.

Anti-goals (what must never happen)
- Export bytes in model context, tool rows, activity events, logs, metrics labels, audit details or the database.
- One capability reading another's exports; a capability reading exports of work it did not start; one user reading another's; a file left by one call exported under another call's task, run or turn.
- An export outliving its retention, the user's erasure or the conversation's deletion.
- Unbounded storage growth from a run that writes in a loop.
- A coordinator replica's memory holding a whole file.

## 4. Constraints

- **Optional dependency** (user). An install without a bucket must behave exactly as today; the feature is off unless configured.
- **Multi-replica coordinator.** Rows are the truth; any replica may run a call, serve a read or lead the sweep; a crash mid-transfer must leave nothing that no one will clean up.
- **256 MiB and more, streamed.** The default per-file limit is 1 GiB; memory per transfer is bounded by one multipart part.
- **One call at a time per warm pod, and conversation pods are shared.** The clear and the move run inside the call's own claim, so they never contend with another call, and they lengthen that claim. A conversation pod serves turns and runs of different tasks and capabilities, so nothing in `/work/out` may outlive the call that made it.
- **The exec protocol is lossy JSON.** A binary-safe executor subcommand is needed; the existing `line` protocol is not touched.
- **`pods/exec` exists only with the warm-sandboxes component.** Export is a warm-pod feature.
- **Task delegations die at task end.** A capability reading after its task ended needs another credential: the file retrieval token (section 8.6).
- **Output rules do not scan binaries.** The design keeps bytes away from rules and guards entirely, consistent with risk 398, and shows them only the metadata.
- **No product dependency on the bucket's extras.** Only plain S3 calls: PutObject, CreateMultipartUpload, UploadPart, CompleteMultipartUpload, AbortMultipartUpload, GetObject, HeadObject, DeleteObject, HeadBucket. No conditional writes, no checksum headers, no versioning, no bucket expiry rules required.

## 5. Approaches

**A. Push to the capability's own pod or PVC.** The coordinator streams the file into the capability (an upload URL in its manifest, or the capability's volume). Pros: the capability has the file at once; no new storage. Cons: the capability must run a receiving endpoint that is reachable from the coordinator and must be up at the moment of the move (a capability restart loses files, or the move must retry and the file waits in a pod that is about to stop); the receiver becomes a new authenticated inbound surface per capability; it serves capabilities only, never the user or an operator; nothing persists past what the capability keeps. Rejected (user).

**B. One RWX volume shared by the capability and the sandboxes.** Runs write to a shared ReadWriteMany volume that the capability mounts. Pros: no copy at all. Cons: needs an RWX storage class (many clusters have none); breaks the workspace isolation the task-workspaces design built (one volume visible to the capability and to every sandbox mounting it; isolation by directory naming and permissions only, enforced by nothing kubeclaw controls); a capability pod is long-lived and outside the sandbox security posture; no size, sha256, audit or retention; no path for the user or an operator. Rejected (user).

**C. Coordinator-held storage** (user). The coordinator pulls the file out of the pod through `pods/exec`, which it already has, keeps it, and serves it through routes with the usual authentication, ownership and audit. Two ways to keep it:
- **C1, a coordinator PVC.** A ReadWriteOnce volume pins the files to one replica: the others cannot write or serve them, which breaks active/active HA (any replica may run a call or serve a read). Making it work needs either an RWX class (the same availability problem as B, now for the control plane) or forwarding every move and read to the replica that holds the volume (a new peer protocol, and a single point of failure for all exports). Rejected.
- **C2, an S3-compatible bucket.** Every replica reaches it; multipart upload streams any size with bounded memory; retention is a delete; the install picks the store (a cloud bucket or a self-hosted one). Cost: an optional external dependency, its credentials and one egress rule. **Chosen** (user).

### 5.1 Backends

kubeclaw talks plain S3, so any compatible store works. The install docs name two that were checked, and recommend neither as part of the chart. MinIO is not recommended: its community repository was archived in April 2026 and marked no longer maintained, and community builds stopped being published in late 2025, so a new install would run an image that receives no fixes.

| | Garage v2.6.0 | SeaweedFS 4.59 (`weed mini`) |
|---|---|---|
| License | AGPL-3.0 | Apache-2.0 |
| Shape | one binary, `--single-node` for one node | master, volume, filer and S3 gateway (one process in `mini`, several in production) |
| Image (uncompressed) | 99 MB | 1128 MB |
| Ready after start | 0.7 s | 5.3 s (incl. bucket) |
| Idle memory | 7 MiB | 86 MiB |
| Peak during a 256 MiB upload and download | 41 MiB | 705 MiB |
| Memory after the transfer | 23 MiB | 705 MiB (not returned) |
| 256 MiB upload / download | 2.3 s / 1.0 s | 2.4 s / 1.2 s |
| Bit-identical round trip, prefix listing, batch delete | yes | yes |
| Notes | no TLS on the S3 port (put a TLS proxy in front); fsync off by default (turn `metadata_fsync` and `data_fsync` on); the default metadata engine is not safe after an unclean shutdown, use the engine Garage's docs recommend for a single node; region is its `s3_region` | conditional writes, checksums and expiry rules supported; fast release pace; default volume size needs tuning on small disks |

Measured on one host, single node, one run each, with a stock S3 command-line client that predates the 2025 default-checksum change; conditional writes and SDK default checksums were not exercised.

Decisions: the CI and cluster e2e fixture is **Garage single-node** (user), as smallest and fastest; INSTALL names Garage as the lightweight choice and SeaweedFS as the Apache-licensed, heavier alternative (about 12 times the idle memory and 17 times the peak, measured) (user/call); **neither is shipped in the chart** (user). AGPL is no concern for a test fixture or for an operator's own install; not bundling it keeps the chart free of it.

Client settings (call): request checksum calculation and response checksum validation both `WHEN_REQUIRED` (the 2025 SDK defaults add CRC trailers that several compatible stores reject), path-style addressing, an explicit endpoint, an explicit region, static credentials. The fixture test exercises every call the coordinator makes, including DeleteObject and AbortMultipartUpload, with these settings.

## 6. Decision table

| # | Question | Chosen | Source |
|---|---|---|---|
| EX1 | Persist beyond the task? | Yes: an export is kept for a retention window after its task ends (EX17). | user |
| EX2 | How files leave | Automatically, after each `sandbox_exec` call; no tool. | user |
| EX3 | Where they are kept | Coordinator side, in an S3-compatible bucket; optional. | user |
| EX4 | Which files | Regular files under `/work/out/` (recursively), not the rest of `/work`. | call |
| EX5 | When | Clear before, export after: inside the call's own claim, `/work/out` is emptied immediately before the command runs, and what is there after the command (when it produced a result line) is moved, before `release`. | user (builder check) |
| EX6 | Which calls | Every call context: agent runs of every kind (capability-started, model-started, foreground, background) and live chat turns. | user |
| EX7 | Which sandboxes | Warm sandboxes of either scope; a sandbox manifest may opt out with `"export": false`. Per-call sandboxes cannot export (no pod to exec into after the call): export needs a warm sandbox. | user (per-call); design (opt-out) |
| EX8 | Move semantics | Streamed pod to bucket (multipart above one part), size and sha256 computed by the coordinator while streaming, the original removed only after the object is committed and the row is `ready`. | call |
| EX9 | Object identity | A fresh UUID per export; objects never overwritten; key `<prefix>/<anchor kind>/<anchor id>/<export id>`. No file name in the key. | call (key by owner/task/id); design (exact key) |
| EX10 | What the model sees | Metadata only: path under `out/`, size, sha256, export id, or a fixed reason it was not exported. Bytes never reach the model, rules, guards, logs or the database. | call |
| EX11 | The anchor of an export | The anchor of the call that left the file, never the pod's: for a run, its scope task when it has one, else its own task (background), else the run (foreground run with no task); for a live turn, the turn. | design (from the builder-check resolution) |
| EX12 | Readers | The user who owns the anchor (user API) and an operator with `read admin:exports` (admin API), always; the capability that owns the anchor (it started the work), only then. A turn anchor has no capability. Delegated access grants do not read exports. | user |
| EX13 | Capability credential | A file retrieval token, scoped to one anchor's exports, handed out when the capability starts work and valid after the task ends (section 8.6). | user (token); design (shape) |
| EX14 | Capability list and delete | Yes, both, with the retrieval token. | user |
| EX15 | Proxy or presigned URL | Every read is proxied by the coordinator; nobody but the coordinator holds bucket credentials or a route to the bucket. | call |
| EX16 | Bucket credentials | The coordinator's own bucket-scoped key, an install Secret; not through the broker. | call |
| EX17 | Retention | `KUBECLAW_EXPORT_RETAIN_SECONDS`, default 3 days after the anchor ends; the leader sweep deletes. | user (default); call (sweep) |
| EX18 | Caps | Per file and per task total, default 1 GiB each; plus per user and install-wide stored totals. | user (1 GB); call (1 GiB reading, per-file default equal); design (user/total caps) |
| EX19 | Docs | "Any S3-compatible store"; Garage and SeaweedFS named and characterised; MinIO not recommended. | user/call |
| EX20 | Leftovers | A file not exported (a cap, a failed transfer, over the per-call file limit, a refused name) is deleted by the next call's clear and is never exported under another anchor; the result says so. | user (builder check) |
| EX21 | Operator delete | `DELETE /admin/exports/:id` with `admin admin:exports`, audited. Users get no delete. | user |
| EX22 | Busy wait during a move | A call waiting on a pod that is busy with a move keeps waiting for the move, bounded by the move's own time limit, not by the waiting call's own budget. | call |

## 7. The `/work/out` convention: clear before, export after

- A call hands a file over by writing it under `/work/out/` (a path of at most 8 components, so at most 7 directories above the file). `/work/out` need not exist; the clear creates nothing.
- **Clear before.** On an export-enabled warm pod (EX7), inside the call's claim and immediately before the command runs, the coordinator empties `/work/out` (the executor's `clear`, section 8.2). A clear that fails refuses the call before the command runs (`the sandbox could not prepare /work/out; try again`), and the row is stopped as for any exec failure, so the pod is replaced. This is what makes a shared conversation pod safe: whatever an earlier call (another turn, another task's run, another capability's run) left there is gone before this call's command starts.
- **Export after.** When the command has produced a result line, every regular file now under `/work/out` was written by this call's command, and is moved under this call's anchor (section 8.1): streamed out and deleted. The executor has killed every process of the call (W4) before the move starts, and the claim keeps any other call out. A process that escaped and is killed by `serve` within its 1 s sweep is the only writer that could race; the identity checks of `read` and `remove` (section 8.2) cover it.
- **Leftovers.** A file that is not exported (over a cap, a failed transfer, beyond the per-call file limit, a refused name or kind) stays until the next call's clear deletes it; it is never exported under another anchor. The result says which files were not exported and that they will be deleted (section 8.4). A call that failed (no result line) moves nothing; its pod is stopped as today, and a later call's clear removes anything a task volume kept.
- `/work/out` is therefore not a place to keep files between calls; the rest of `/work` is unchanged. The model is told this in the sandbox's description (section 10.1).
- Sizing note for INSTALL: a 256 MiB file needs `limits.work_mib` above 256 (or a task volume) because the file sits in `/work` until it is moved.

## 8. Design

### 8.1 Where export applies and the anchor

A call clears and exports when: exports are configured on the install (section 9); the sandbox is warm and its manifest does not say `"export": false`. Every call context qualifies (EX6). The export belongs to the **call's anchor**, computed from the call's context, never from the pod's key:

- **Agent run** (`TurnKind::AgentRun`): its scope task when it has one (sibling runs of a capability task, and foreground children inside such a run, share the capability task); else the run's own task (a model-started background run); else the run (`agent_run` row: a foreground run with no task, such as a model's subagent from a live turn or a capability's foreground `POST /v1/agent-runs`).
- **Live chat turn** (any other turn kind that may call `sandbox_exec`): the turn, by its turn id.

`scope_and_budget_root_of` (`crates/store/src/task_budget.rs:65`) is extended to return, in the same one read, the scope task's `source`, `capability`, `principal` and `conversation_id`; `resolve_scope_task` (`task/agent.rs:98`) carries them in the context with the scope task. A run with no task reads its `agent_run` row (`started_by`, `started_via`) once at execution start; a turn needs no read (its principal and conversation are in the context).

The anchor's **owning capability**, the only capability that may ever read its exports: the task's `capability` when the anchor task's `source` is `capability`; the run's `started_via` capability for a run anchor a capability started; none otherwise (model-started runs, API runs, turns). A capability whose tool a model-started run or a turn called owns nothing.

On a conversation pod, consecutive calls of different contexts each clear first and export only their own files, so a turn's file never lands under a run's anchor or a capability's, and the reverse.

### 8.2 Executor subcommand `kubeclaw-exec out`

A new subcommand of the existing binary. Like `line`, it reads one JSON spec line on stdin (stdin never reaches EOF), so no file name ever appears in the exec request's command arguments, which the API server can record in its own audit log. Four operations, `"v": 1`:

- `{"v":1,"op":"clear"}` empties `/work/out` and prints `{"v":1,"cleared":N}`: it walks the tree with the rules of `list` below, unlinks every entry that is not a directory (a symlink is unlinked, never followed; any kind of file goes), removes subdirectories bottom-up, and keeps `/work/out` itself if it is a directory. A `/work/out` that is a symlink or not a directory is unlinked (it is replaced by nothing). Entries on another mount (`RESOLVE_NO_XDEV`) are refused with `{"v":1,"error":"out_cross_mount"}`, and so is an entry it could not remove (`{"v":1,"error":"clear_failed"}`); either refuses the call (section 7).

- `{"v":1,"op":"list"}` prints one JSON line: `{"v":1,"files":[{"path":"a/b.bin","size":N,"dev":D,"ino":I,"mtime_ns":T}],"refused":[{"path":"x","why":"not_regular"|"bad_name"|"too_deep"}],"more":bool}`. It opens `/work/out` with `O_DIRECTORY|O_NOFOLLOW` (a symlink or non-directory `/work/out` is `{"v":1,"error":"out_not_directory"}`) and walks it with `openat2(RESOLVE_BENEATH|RESOLVE_NO_SYMLINKS|RESOLVE_NO_MAGICLINKS|RESOLVE_NO_XDEV)` per entry; a kernel without `openat2` answers `{"v":1,"error":"unsupported"}` (refuse rather than fall back to path strings). Symlinks, devices, FIFOs and sockets are listed as `not_regular` and never followed or opened. Names must be valid UTF-8 without control characters, each component at most 255 bytes, the whole path at most 1024 bytes (`bad_name`); depth at most 8 path components (`too_deep`; the same limit as section 7). At most 1000 entries (`more`). Ordered by path.
- `{"v":1,"op":"read","path":"a/b.bin","size":N,"dev":D,"ino":I}` opens the file the same way, checks with `fstat` that it is regular and has the listed `dev`, `ino` and `size`, then writes exactly `size` raw bytes to stdout and exits 0. Any mismatch before the first byte, or a short read, exits non-zero (the exec status reports it; there is no in-band trailer). Stdout is a raw byte stream; nothing is decoded.
- `{"v":1,"op":"remove","path":"a/b.bin","dev":D,"ino":I,"size":N,"mtime_ns":T}` unlinks the name only if it still resolves (same rules) to that `dev`, `ino`, `size` and `mtime_ns`; prints `{"v":1,"removed":true|false}`. A hard-linked file loses only this name (`/work` is its own mount, so a link cannot reach outside it).

The `install`, `serve`, `line` and bare forms are unchanged byte for byte.

### 8.3 The move pipeline

The clear runs in `turn/warm.rs` `dispatch` after the claim (and the pre-approval check) and before `warm_exec`, through a new `JobRunner::warm_out_op` (the existing capped JSON read with an `out` spec); its time counts against the call's timeout. The move runs after the result line parsed and before `store::release`, while the heartbeat still holds the claim; a heartbeat that finds the row stopped aborts the move like a failed transfer (TW24's rule: the task or pod is ending). Per call, after the command:

1. **List** through a new `JobRunner::warm_out_list` (the existing capped read; the answer is small JSON). Nothing listed: no note, no row, no bucket call. A listing error adds one note line and stops.
2. **Per file, in path order, at most 64 files and at most 600 s of moving per call** (fixed constants; what is left is not exported and is deleted by the next call's clear, and the note says how many):
   a. **Pre-check** the size against `KUBECLAW_EXPORT_FILE_MAX_BYTES`.
   b. **Reserve** in one transaction: lock the anchor (the task row `FOR SHARE` with `status = 'running'`, or the `agent_run` row with a non-terminal status, so a reservation serialises against the anchor ending, as TW22 does; a turn anchor has no row to lock, its call is in progress by construction), take `pg_advisory_xact_lock` on the anchor id and on the principal, check the anchor total (bytes and the 1000-file limit), the principal total and the install total, each counting `uploading` and `ready` rows, then insert the export row in state `uploading` with the listed size, the new export id and its object key. A cap reached refuses this file (not exported) and later files are still tried (a smaller one may fit).
   c. **Stream** through a new `JobRunner::warm_out_read(pod, spec, deadline) -> (byte stream, completion)`: the stdout of the `read` operation as an async stream with no cap other than the declared size. The coordinator hashes (sha256) and counts while it fills one part buffer of 8 MiB (fixed); a file at most one part long goes up as one PutObject, a longer one as CreateMultipartUpload (the upload id is written to the row before the first part) then UploadPart per full buffer. More bytes than the declared size, fewer at EOF, a non-success exec status, or a deadline of 300 s per file (fixed) all abort.
   d. **Commit:** CompleteMultipartUpload (or the PutObject returned), then `UPDATE run_export SET state = 'ready', sha256 = $h, committed_at = now() WHERE id = $id AND state = 'uploading'`. Zero rows (the sweep reclaimed it, or an erase marked it `erasing`): delete the object, leave the file (the next clear deletes it), note `the transfer failed`.
   e. **Remove** the original with the `remove` operation. `removed: false` (the file changed or vanished between list and remove) leaves it in place: the export is still valid for the bytes that were read, the note says so, and the next clear deletes the file.
   f. **Abort path:** AbortMultipartUpload (or DeleteObject for a single put), delete the row, leave the file for the next clear, note the reason. An abort that itself fails leaves the row `uploading`; the sweep finishes it.
3. A per-replica semaphore of 4 concurrent file transfers (fixed) bounds memory to about 32 MiB of part buffers; waiting for it counts against the 600 s.
4. **Busy wait while moving** (call). When the move starts, the warm row records `moving_until` = now + 600 s + 30 s slack (a new nullable column on `warm_sandbox`, cleared at `release`). `busy_wait_budget` (`turn/warm_task.rs:20`) and the busy loop keep a waiting call waiting while the holder's `moving_until` is in the future, past the waiter's own 30 s or 600 s budget and its call timeout, bounded by `moving_until`; then the usual budget applies again from that point. A waiter never waits on a move longer than the move's own limit.

Ordering consequences, stated: if `release` then reports the row was stopped (`Ok(false)`), the call's output is discarded as today, but exports already committed stay committed and listed. A replica that dies after commit and before the remove leaves the file in `/work/out`; the next call's clear deletes it, so it is never exported twice or under another anchor.

### 8.4 What the model, the rules and the guards see

`finish` appends one text block to the result content after the call's own blocks (so it passes through the output rules and the `on_tool_result` guards like any other result text; they see the metadata and never bytes):

```
[exported out/<path>: <size> bytes, sha256 <64 hex>, export <uuid>]
[not exported out/<path>: <reason>; it will be deleted before the next command in this sandbox]
[<n> more file(s) in /work/out were not exported (at most 64 per call); they will be deleted before the next command in this sandbox]
```

Fixed reasons: `larger than the per-file limit of <n> bytes`, `the task's export limit is reached`, `the user's export storage is full`, `export storage is full`, `not a regular file`, `the name is not allowed`, `export storage is unavailable`, `the transfer failed`, `the file changed while it was read`; and for an export whose remove failed: `[exported out/<path>: ...; the file was changed after it was read; it will be deleted before the next command in this sandbox]`. A listing error or a `/work/out` that is not a directory: `[/work/out could not be read; nothing was exported, and it will be cleared before the next command in this sandbox]`. The model can act on a refusal within its own call context only by producing the file again in a later call (smaller, or after the user frees storage). Paths are written as listed (valid UTF-8, no control characters). The rows, the activity stream and the channel get the same text as any result; the bytes are never in any of them.

### 8.5 Schema: migration `0133_run_exports.sql`

```
run_export (
  id              UUID PRIMARY KEY,
  anchor_task     UUID NULL,          -- no FK, as conversation_id elsewhere; task rows are never deleted
  anchor_run      UUID NULL,          -- set only for a run anchor
  anchor_turn     TEXT NULL,          -- set only for a turn anchor (the turn id)
  capability      TEXT NULL,          -- the owning capability, NULL when none (always NULL for a turn)
  principal       UUID NOT NULL,
  conversation_id UUID NULL,
  run_id          UUID NULL,          -- the run whose call moved it; NULL for a turn
  sandbox         TEXT NOT NULL,
  path            TEXT NOT NULL,      -- relative to /work/out; '[erased]' once erased
  size            BIGINT NOT NULL CHECK (size >= 0),
  sha256          BYTEA NULL CHECK (sha256 IS NULL OR length(sha256) = 32),
  object_key      TEXT NOT NULL UNIQUE,
  upload_id       TEXT NULL,
  state           TEXT NOT NULL CHECK (state IN ('uploading','ready','erasing')),
  created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
  committed_at    TIMESTAMPTZ NULL,
  CHECK (num_nonnulls(anchor_task, anchor_run, anchor_turn) = 1),
  CHECK (anchor_turn IS NULL OR (capability IS NULL AND run_id IS NULL)),
  CHECK (state <> 'ready' OR (sha256 IS NOT NULL AND committed_at IS NOT NULL))
)
```

The same migration adds `warm_sandbox.moving_until TIMESTAMPTZ NULL` (section 8.3, step 4).

Indexes on `(anchor_task)`, `(anchor_run)`, `(anchor_turn)`, `(principal, state)`, `(conversation_id)`, `(state, created_at)`. The row holds metadata only. Object key: `<KUBECLAW_EXPORT_S3_PREFIX>/task/<anchor_task>/<id>` or `<prefix>/run/<anchor_run>/<id>` or `<prefix>/turn/<sha256 of the turn id, hex>/<id>`; the capability is a column, not a key segment, so an anchor never moves when ownership is read. The file name never reaches the bucket.

`expires_at` is derived, not stored: the anchor's `ended_at` (task, or `agent_run`) plus the retention; while the anchor runs it is null. A turn anchor's clock starts at `committed_at` (a turn ends within minutes of its call, and the turn row has its own retention). An `agent_run` row that run retention deletes takes its exports with it (section 8.10), so a run anchor never outlives its row.

### 8.6 The file retrieval token

A new token type minted by the coordinator key ring: `typ` `export-read`, `aud` `kubeclaw-export` (so it can never verify as a delegation, whose `aud` is `kubeclaw-gateway`, and no delegation verifies as it). Claims: `sub` the capability's service principal id, `cap` the capability, `anchor` `{"task": uuid}` or `{"run": uuid}`, `epoch` the service principal's `token_epoch` at mint, `iat`, `exp`, `jti`. It authorises exactly: list, read and delete the exports of that one anchor whose `capability` column equals `cap`.

- **Lifetime.** `exp` = `iat` + 30 days + `KUBECLAW_EXPORT_RETAIN_SECONDS` (fixed formula), so it outlives the task and the retention of anything a normal task produces, and is never valid forever. In practice validity ends earlier, with the rows: after retention, erasure or delete there is nothing to read (`404`). A capability whose task runs longer refreshes it (below).
- **Revocation.** Retired signing keys keep verifying what they signed, so rotating the key ring does not revoke a retrieval token; revocation is by state read on every use: the service principal not `active` (an operator disables it), or its `token_epoch` above the token's `epoch` (an operator's `service-token rotate`), is `401` (`token_revoked`, as for service delegations). The user's erasure, the conversation's deletion and run retention erase the rows, so the token finds nothing. Deleting the capability from the registry is `403` (`via_unknown`), and so is a live manifest that no longer declares `uses.exports` (`not_declared`); both are read on every use. There is no per-token revocation list.
- **Issued when the capability starts work** (user), only to a capability whose live manifest declares `uses.exports: true` (call: an explicit opt-in to receive credentials; its runs export whether or not it declares it):
  - `POST /v1/agent-runs` with `"background": true`: the `202` run view (and a replayed start) carries `export_token` for the anchor of the new run, which is the capability's own task.
  - `POST /v1/agent-runs` foreground: the response carries `export_token` for the run's anchor (its scope task when it has one, else the run).
  - A capability that only answers plain tool calls and reports a task with `_meta["kubeclaw/task"]` receives no coordinator response to carry it, so it fetches one: `POST /v1/tasks/:external_id/export-token` with its service token (the existing task-route admission, `uses.exports`), answering `201 {"export_token": "...", "expires_at": "..."}` for that task, running or ended. The same route refreshes a token. A capability never receives a token for an anchor it does not own: the exports of a model-started run or of a live turn are not readable by any capability, even one whose tool the run or turn called. Turn anchors have no token at all.
  - Never placed in a `tools/call` request, a log line, an audit detail or a model-visible text.

### 8.7 Routes

Gateway (capability, retrieval token in `Authorization: Bearer` or `x-kubeclaw-export-token`; the pre-auth and `Other` permits as every gateway route; route label `exports` in `gateway/metrics.rs` `route_label`; the Anthropic error shape):

| Route | Answer |
|---|---|
| `GET /v1/exports` | `{items, next_cursor}` of the token's anchor's `ready` exports, oldest first, `limit` 1..=100 (default 100), `cursor`. Item: `{id, path, size, sha256, run_id, sandbox, created_at, expires_at}`. |
| `GET /v1/exports/:id` | the bytes (section 8.8) |
| `DELETE /v1/exports/:id` | `204`; the row goes to `erasing` (the sweep deletes the object). A repeated delete is `204` while the row still exists (`erasing`), and the one `404` once the sweep has removed it. |

An id that is not a UUID, that belongs to another anchor, or another capability, or is `uploading`/`erasing`, is the one `404 not_found_error` `not_found: unknown export`, never distinguished, its probe audited under `export-probe:<capability>` at most once a minute per capability (the `tasks.rs` `not_found` limiter). An invalid or expired token is `401 authentication_error` with the existing codes.

User API (admin listener, the user's session or API key; the standard envelope):

| Route | Answer |
|---|---|
| `GET /v1/exports` | the caller's own `ready` exports (`principal` = caller), newest first, `{items, next_cursor}`; filters `task` (a task id), `run` (a run id) and `turn` (a turn id); item as above plus `anchor` and `capability`. |
| `GET /v1/exports/:id` | the item |
| `GET /v1/exports/:id/content` | the bytes |

The user's own exports include those of their live turns (filter `turn`). Another user's id is `404 not_found`, as any unknown id.

Admin API (`admin:exports`, a new canonical resource):

| Route | Permission | Answer |
|---|---|---|
| `GET /admin/exports` | `read` | every export, filters `user`, `task`, `run`, `turn`, `capability`, `status` |
| `GET /admin/exports/:id` | `read` | the item, with `status` and `user` |
| `GET /admin/exports/:id/content` | `read` | the bytes (`ready` only) |
| `DELETE /admin/exports/:id` | `admin` | `204`; the row goes to `erasing`, its path to `[erased]`, the sweep deletes the object; audited (verb `delete`, via `admin`). A repeated or unknown id is `204` too (the row is deleted after the sweep, so a gone id cannot be told from one that never existed: the API's delete convention). |

Users get no delete. Delegated access grants (`/v1/delegated/*`) do not read exports.

`admin:exports` joins the resources that "see every user's data" (`docs/ADMIN-API.md`, the operator lists and the effective-permissions report), since it reads user files.

Every route is in `docs/openapi.json` and the route inventory tests.

### 8.8 Reading the bytes

Pipeline (all three surfaces): authenticate, admit, resolve the row (`ready`), take a read permit (8 per replica, 2 per capability or per user, fixed; a full pool is `429` with `Retry-After: 1`), write the audit allow row (fail closed: no row, no bytes), then GetObject and stream the body to the response. Headers: `Content-Type: application/octet-stream`, `Content-Length: <size>`, `Cache-Control: no-store`, `X-Content-Type-Options: nosniff`, `X-Kubeclaw-Export-Sha256: <hex>`, `X-Kubeclaw-Export-Path: <RFC 5987-encoded path>`. No range support; `HEAD` on a content route answers `405`.

Integrity: the coordinator hashes the stream as it forwards it and holds back the last 64 KiB until the hash of the whole object matches the row; a mismatch, a short object or a bucket error mid-stream aborts the connection (the client sees fewer bytes than `Content-Length`), counts it and logs the export id. A bucket error before the first byte is `502` (gateway `upstream_unavailable`, admin `bad_gateway`). The admin listener's 30 s whole-request timeout does not apply to the two content routes; they use a 30 s no-progress timeout instead (the gateway's equivalent likewise). No response body is ever logged or buffered whole.

### 8.9 Retention, deletion and the sweep

A leader duty, `task/export_sweep.rs`, every 60 s, database steps first:
1. **Expire:** `ready` rows whose anchor ended (a turn anchor: was committed) more than `KUBECLAW_EXPORT_RETAIN_SECONDS` ago go to `erasing`.
2. **Reclaim:** `uploading` rows older than 15 minutes (longer than the longest move a call can make, fixed): AbortMultipartUpload when `upload_id` is set, DeleteObject, delete the row.
3. **Delete:** `erasing` rows, up to 100 per tick: DeleteObject (a 404 is success), then delete the row. A failure keeps the row for the next tick and counts it.

Steps 2 and 3 need the bucket; with exports configured but the bucket unreachable they wait. With exports switched off while rows remain, the coordinator logs a warning at startup naming the row count; nothing is swept until it is switched on again. A bucket expiry rule (objects older than retention plus a margin) is an optional backstop the INSTALL section describes; it is not required.

### 8.10 Erase and run retention

`run_export::erase_principal(tx, user)` and `run_export::erase_conversation(tx, conv)` are called in the existing erase transactions after `volume::erase_*`: `UPDATE run_export SET state = 'erasing', path = '[erased]'` for the principal's rows (or the conversation's). This covers the admin erase, self-erase, the conversation delete and conversation retention, which all run these transactions.

Run retention is a separate deletion path that does not run the erase transaction: `prune_agent_runs_batch` (`crates/store/src/retention.rs:146`) deletes `agent_run` rows and returns API-run conversations that the loop then deletes. It gains, in its own batch transaction, `UPDATE run_export SET state = 'erasing', path = '[erased]' WHERE anchor_run = ANY(<deleted run ids>) OR conversation_id = ANY(<returned API conversations>)`, so a run anchor's exports never outlive the run row, and an API conversation removed this way takes its exports with it. Any later path that deletes runs, turns or conversations must do the same; a test pins the known paths.

The sweep deletes the objects within a tick; the routes stop serving at commit. An in-flight move finds its row `erasing` at commit and deletes its own object (8.3 d). Removing a capability from the registry does not erase its exports; they expire by retention and the user and operators can still read them.

## 9. Configuration and install

Environment (coordinator; the repo's validation style: digits only, ranges, a bad value is a startup error):

| Variable | Default | Meaning |
|---|---|---|
| `KUBECLAW_EXPORTS` | `false` | Turn exports on. On requires the four S3 settings marked required, or startup fails. |
| `KUBECLAW_EXPORT_S3_ENDPOINT` | (required) | `http(s)://host:port`. Plain `http` only to an in-cluster address. |
| `KUBECLAW_EXPORT_S3_REGION` | (required) | The store's region (Garage: its `s3_region`). |
| `KUBECLAW_EXPORT_S3_BUCKET` | (required) | |
| `KUBECLAW_EXPORT_S3_PREFIX` | `kubeclaw-exports` | Key prefix; lets one bucket serve several installs. |
| `KUBECLAW_EXPORT_S3_ACCESS_KEY_ID`, `KUBECLAW_EXPORT_S3_SECRET_ACCESS_KEY` | (required) | From the install Secret `export-bucket-credentials` (`secretKeyRef`), never a literal. |
| `KUBECLAW_EXPORT_FILE_MAX_BYTES` | `1073741824` | Per file, `1048576..=17179869184`. |
| `KUBECLAW_EXPORT_TASK_MAX_BYTES` | `1073741824` | Per anchor total, same range, at least the per-file value. |
| `KUBECLAW_EXPORT_PRINCIPAL_MAX_BYTES` | `10737418240` | Stored per user, `0` = no limit. |
| `KUBECLAW_EXPORT_TOTAL_MAX_BYTES` | `107374182400` | Stored install-wide, `0` = no limit. |
| `KUBECLAW_EXPORT_RETAIN_SECONDS` | `259200` | After the anchor ends, `3600..=7776000`. |

Path-style addressing and `WHEN_REQUIRED` checksums are fixed, not settings. The 1 GiB reading of the user's "1 GB" and the per-file default equal to the per-task default are calls; the user and install-wide caps and their defaults are design.

Startup: with `KUBECLAW_EXPORTS=true`, HeadBucket once; a failure logs an error and leaves the feature on but `unavailable` (moves note `export storage is unavailable`, reads answer `502`), re-probed every 60 s, with a gauge. Sandbox manifests: `"export": false` (boolean, default true) in `manifest-sandbox.schema.json`, accepted on any sandbox, meaningful only on warm ones; not part of the fingerprint (it changes nothing in the pod). Capability manifests: `uses.exports` (boolean, capability manifests only, not a gateway target for turn delegations, like `uses.tasks`).

Deploy: a new optional component `deploy/components/exports` adds the environment, the `secretKeyRef`s and a NetworkPolicy allowing coordinator egress to the bucket (the operator sets the address or selector; a template with a placeholder). The chart gets `exports.enabled`, `exports.s3.{endpoint,region,bucket,prefix}`, `exports.credentialsSecret`, the caps and retention, and the egress rule; no object store. INSTALL gains a section: bucket and key creation for Garage (single node: `garage bucket create`, `garage key create`, `garage bucket allow --read --write`; TLS proxy; fsync settings; the recommended single-node metadata engine) and for SeaweedFS, a bucket-scoped key with only object read, write, delete and multipart rights, the optional expiry backstop, the sizing note of section 7, and that warm sandboxes (and so the warm-sandboxes component) are required.

## 10. Model text, metrics, audit, logs

### 10.1 Model-visible texts

The sandbox description (`state_sentence`, `turn/sandbox.rs`) of a warm sandbox with export on gains, in every call context: `/work/out/ is emptied before each command; files your command leaves there are exported after it and listed in the result (they can be read later outside this conversation's tools), then removed. Keep files you need between calls elsewhere in /work.` Not shown when exports are off or the sandbox opts out. The result note lines are those of 8.4; a clear that fails refuses the call with `the sandbox could not prepare /work/out; try again`.

### 10.2 Metrics

`kubeclaw_export_files_total{outcome}` (`exported`, each refusal reason as a snake_case label, `failed`), `kubeclaw_export_bytes_total{direction="in"|"out"}`, `kubeclaw_export_move_seconds` (histogram), `kubeclaw_export_stored_bytes` and `kubeclaw_export_objects` (gauges, leader), `kubeclaw_export_sweep_deleted_total{reason="expired"|"erased"|"reclaimed"}` (`expired` a row whose retention ended, `erased` any other row the sweep took out in `erasing`, `reclaimed` an upload that never finished), `kubeclaw_export_sweep_failures_total`, `kubeclaw_export_sweep_backed_off` (gauge: rows the sweep is backing off from after their object could not be removed), `kubeclaw_export_reads_total{surface="gateway"|"user"|"admin",outcome}` (`ok`, `aborted`, `integrity`), `kubeclaw_export_storage_available` (0/1). No label carries a path, an id, a user or a capability name beyond the bounded set.

### 10.3 Audit

One row per committed export: resource `export:<id>`, verb `write`, principal the call's principal, via `tool:sandbox_exec`, detail `{run_id or turn_id, anchor, size, sha256}`. One per read and per delete, before the bytes: resource `export:<id>`, verb `read` or `delete`, principal the reader (the service principal, the user, or the operator), via `capability:<name>`, `user` or `admin`, detail `{anchor, owner: <principal id>}`. Refused probes as in 8.7. Paths are not in audit details (they are user content and audit outlives erasure).

### 10.4 Logs

Export id, size, outcome and reason codes only. Never a path, a token, bytes or a body. The S3 client's own logging is kept at `warn` and must not log request or response bodies.

## 11. Multi-replica behaviour

The move runs on the replica that runs the call; the reservation is a transaction with advisory locks, so caps hold across replicas. Any replica serves any read (the row and the bucket are shared). The sweep is a leader duty. A replica that dies mid-move leaves an `uploading` row (with its upload id) that the leader reclaims after 15 minutes, and the file in `/work/out`, which the next call's clear deletes. A replica that dies after commit and before the remove leaves the export committed and the file for the next clear: never a duplicate (8.3). Tokens verify on any replica (the shared key ring).

## 12. Security analysis

- **Isolation keys.** Every row carries principal, conversation, anchor (task, run or turn) and owning capability. A capability is admitted only by a retrieval token naming one anchor, and the row must match both the anchor and the token's capability; a user only for rows with their principal; an operator only with `admin:exports`. Export ids are random UUIDs, but authority never rests on secrecy of the id.
- **Shared conversation pods: clear before, export after.** A conversation-scoped warm pod serves live turns, foreground runs and runs of other tasks and capabilities in one conversation. Because `/work/out` is emptied inside each call's claim before its command runs, and moved inside the same claim after it, the files exported under an anchor are exactly those that call's own command wrote. A file one context leaves (a refusal, a failure, over the file limit) is deleted by the next call's clear and never exported under another context's anchor, so a capability can never receive a file made by a turn, a model-started run or another capability's run that shared the pod. What remains shared is the rest of `/work`, as today: a call can still read what an earlier call of the same conversation left elsewhere in `/work` and copy it into `/work/out`, but only within one user's conversation, and only the parties already entitled to that call's anchor can read the result.
- **Who can read what.** The user who owns the anchor and operators with `admin:exports`, always. The owning capability only for work it started (its task, the runs under it, its own foreground runs). Model-started runs, API runs and live turns: the user and operators only. A capability whose tool a model-started run or a turn called gets nothing. Delegated access grants read nothing.
- **Sibling sharing.** All runs of one capability task share one anchor and one workspace already (TW1); their exports are one set, as their files were.
- **Path attacks.** The executor never follows a symlink, never crosses a mount, never leaves `/work/out`, re-checks the inode at read and at remove, and takes its spec on stdin. A command that plants a symlink to a secret gets `not a regular file`, and the clear unlinks the symlink without following it. The coordinator never builds a filesystem path.
- **Bytes off the model path.** Bytes travel pod to coordinator to bucket to reader; they never enter a tool result, a row, an activity event, a log or a guard request. Rules and guards see metadata only (consistent with risk 398): a guard cannot veto an export's content, only react to the metadata line. This is the main accepted risk (section 13).
- **Exfiltration.** A run could use exports to pass data to the capability that started it; that capability already receives the run's report and directs the run, so no new party gains access. A model-started run's or a turn's exports go only to its own user and operators.
- **Storage abuse.** Four caps (file, anchor, user, install) and the 64-files-per-call limit bound growth; retention bounds time. A turn anchor's per-anchor cap applies per turn, so the user and install caps are the real bound for chat use.
- **Credentials.** Only the coordinator holds bucket credentials (EX16); the bucket needs no route from workloads; no presigned URL exists. A leaked retrieval token reads one anchor's exports of one capability until the operator disables the capability's service principal or rotates its service token (epoch), which revokes every retrieval token it holds; signing-key rotation does not, because retired keys still verify.
- **Erasure.** User erase, conversation delete (including conversation retention) and run retention mark rows at once and delete objects within a sweep tick; task results being scrubbed does not erase exports (they follow the principal, the conversation, the run and retention).
- **Integrity.** sha256 computed on the way in and verified on the way out; a mismatch never completes a response.

## 13. Docs to amend and risks to add

- `docs/capability-author-guide.md`: the 5p table row "Files and attachments" (line 2815, "files out are dropped") and 5q "Files" (lines 2972-2974) gain a pointer to a new section **5s. Files out of runs (`/work/out`)**: the convention (cleared before each command, exported after), the token (where it comes from, how to refresh, how it is revoked), the gateway routes, the limits, and that model-started runs and turns are not readable by capabilities. Section 5r (manifest reference) gains `uses.exports`.
- `docs/tool-author-guide.md` (warm sandboxes): `/work/out` is cleared before each command and exported after, `"export": false`, export needs a warm sandbox (per-call sandboxes cannot export), the sizing note, the busy wait during a move.
- `docs/INSTALL.md`: line 6058 "Files are dropped" amended; the new section of 9; the variable table; the operator data-visibility lists gain `admin:exports`.
- `docs/ADMIN-API.md`: the user and admin routes (including `DELETE /admin/exports/:id`), `admin:exports` in the canonical resource list and the "who can see a user" lists; delegated access does not cover exports.
- `docs/specs/2026-12-23-v2-task-workspaces.md` TW11: "results leave through tool results and attachments" becomes "results leave through tool results, attachments and `/work/out` exports (`docs/specs/2026-12-30-v2-run-file-export.md`)".
- `docs/openapi.json`, CHANGELOG, PROJECT-STATE (status row, current numbers, risks).
- Risks to add (provisional 618 onward): (a) exported bytes are never seen by output rules or guards, only their metadata (extends 398); (b) a retrieval token is a bearer credential valid for weeks, revoked only by disabling the capability's service principal or rotating its service token, not by signing-key rotation; (c) a file not exported (cap, failure, over 64 per call) is deleted by the next call's clear, so a model that ignores the note loses it, and a program that expected `/work/out` to persist between calls breaks; (d) a move lengthens the call's claim, and a call waiting on the pod waits for the move beyond its own busy-wait budget and timeout (up to the move's limit of about 10 minutes), so a live turn behind a large export on a shared conversation pod can stall for minutes; (e) exports depend on an external store the project does not ship: its durability (Garage's fsync defaults), TLS and backups are the operator's; (f) streaming hundreds of MiB through `pods/exec` loads the API server; (g) an operator with `read admin:exports` reads users' files.

## 14. Open questions

None. The items left open in review (live turns, per-call sandboxes, user and operator delete, delegated access, the busy wait during a move) are decided in the tables above (EX6, EX7, EX21, EX12, EX22).

## 15. Test plan

Unit
- Executor `out clear`: empties nested trees, unlinks a symlinked `/work/out` and symlinks inside it without following them, refuses a cross-mount entry, reports a count.
- Executor `out`: list ordering, depth and name rules, symlink at `/work/out` and inside it, FIFO and device entries, a hard link, `openat2` refusal path; `read` writes exactly `size` raw bytes including invalid UTF-8 and NUL; inode or size change before read is refused; short read exits non-zero; `remove` refuses a replaced file; spec arrives on stdin, never argv.
- Note text table (each reason, the "more files" line, the changed-file line); `route_label("/v1/exports/x") == "exports"`; config parsing table (ranges, required set, per-task at least per-file); token: mint and verify, `aud` cross-rejection both ways with delegations, `epoch` and `exp` checks; key scheme.
- Fetch streamer: hash verified before the held-back tail is sent; mismatch and short object abort.

Integration (real Postgres; S3 via an in-process fake S3 for most tests, the Garage fixture for the client-compatibility test)
- Clear before: the fake runner records `clear` before the command spec on every export-enabled call and none on an opted-out sandbox; a failed clear refuses the call without running the command and stops the row.
- Shared conversation pod: a turn leaves a file it cannot export (over the cap); the next call, a capability run's, exports nothing of it and the file is gone; a turn's exports carry the turn anchor and no capability; a run's carry its anchor.
- Busy wait: a waiter behind a holder with `moving_until` in the future keeps waiting past its own budget and stops at `moving_until`; `busy_wait_budget` table tests updated.
- Move with the fake job runner (`warm_out_list`/`warm_out_read` scripted): single put, multipart, each refusal, every cap across two concurrent reservations, abort on short stream, commit against an `erasing` row, remove `false`, 64-file and 600 s limits, heartbeat stop mid-move.
- Anchor resolution for each run kind and for a live turn, through the extended `scope_and_budget_root_of`; ownership: capability token for another anchor and another capability get the same 404; user A cannot read B's; admin needs `read admin:exports` to read and `admin admin:exports` to delete; the delete is audited and repeated deletes answer `204`; delegated routes expose nothing.
- Retrieval token issuance on background start, replay, foreground start, the service-token route; not issued without `uses.exports`; revoked on service principal disable and rotate.
- Run retention: `prune_agent_runs_batch` marks the deleted runs' exports and the returned API conversations' exports `erasing` in its transaction.
- Sweep: expiry by task end, by run end and by turn commit time, reclaim of stale `uploading` with abort, delete idempotence; erase: principal and conversation erase mark rows and scrub paths in the erase transaction.
- Audit row written before the first byte; a failing audit write sends no bytes.
- No bytes in the database: after a move, no column of any table holds the file content (scan `run_export` and the tool row for a 1 MiB random marker).
- Garage fixture: every S3 call the coordinator uses, with `WHEN_REQUIRED` and path style, including DeleteObject and AbortMultipartUpload.

Cluster e2e (Garage single-node fixture in the e2e overlay, warm-sandboxes component on)
- Acceptance 1: a capability-started background run writes a 256 MiB random file to `/work/out`; the capability fetches it with its token after the task ended; the bytes are bit-identical (sha256 and byte compare) and `/work/out` is empty.
- Acceptance 2: a second capability, a token for another task, a second user and an operator without `admin:exports` all get 404/403; the owning user and an operator with `read admin:exports` read it.
- Acceptance 3: the model transcript, the tool row, the activity events, coordinator logs and the database contain the metadata line and never a marker string embedded in the file.
- A live chat turn's export is readable by its user and an operator, not by any capability; an operator deletes one and the object leaves the bucket.
- A model-started run's export is readable by its user, not by any capability; retention with a short setting deletes the object from the bucket; user erasure deletes it.

## 16. Left to the builder

- The S3 client library (the official Rust SDK crate for S3 is the expected choice, with only the features needed) and how the fake S3 for tests is built.
- Internal module names, the exact `JobRunner` signatures, how the read stream is wired from the exec websocket.
- The cursor encoding of the list routes (reuse the existing page helper).
- Whether the 64 KiB held-back tail is 64 KiB or one read chunk, if a different size falls out naturally.
- The exact INSTALL wording of the Garage and SeaweedFS recipes, and the egress NetworkPolicy template's placeholder form.
- Test file layout.

## 17. Out of scope

A model-called export tool; exporting into attachments or the user's channel; uploads to capability-named URLs; presigned URLs; range reads and resumable downloads; per-file notifications; a quota kind for reads (the read permits bound them); shipping an object store; erasing exports when a capability is unregistered.

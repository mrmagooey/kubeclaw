# v2 writable scratch for every tool Job

Status: approved decisions S1-S14 (auto-develop, three coherence-review rounds); design for implementation.
Date 2026-10-25. Branch `feat/tool-scratch` off v2 @ b2f615bd. Item 1 of the tool-pod programme (items 2-5: standard
`HTTPS_PROXY` for `public` entries, `tcp` entries for tools, operator egress profiles, small pod-spec options).

## 1. Problem

A tool Job pod has no writable path. The pod builder (`crates/coordinator/src/jobs/k8s.rs`, `build_job_spec_with`) sets
`readOnlyRootFilesystem: true`, uid/gid 65532, drops every capability, and mounts only the read-only token Secret files, plus a
`workspace` emptyDir when the manifest says `needs_workspace: true`. That workspace is sized to the attachments plus 1 MiB
(`k8s.rs:526-535`) and is filled by an init container. There is no `/tmp`, no `HOME`, no `TMPDIR`.

So any unmodified program that writes a temporary file or a cache fails: pandoc, ffmpeg, LibreOffice, Python and pip, npm, git, most
CLIs. Only tools written for this pod shape run. This spec gives every tool Job private, size-bounded scratch space. It is an
interface (a mount, two variables, one manifest field, one operator cap), with no content.

## 2. Goals and non-goals

Goals:
- Every tool Job, foreground and background, gets a writable disk-backed emptyDir at `/tmp`, with `HOME=/tmp` and `TMPDIR=/tmp`.
- A tool may ask for a size (`scratch_mib`); the operator sets a ceiling (`KUBECLAW_TOOL_SCRATCH_MAX_MIB`).
- A tool that exceeds its scratch space is never reported as a success.

Non-goals:
- Any change to the attachment workspace (`needs_workspace`), its sizing or its init container.
- Capability pods (they ship their own charts).
- Scheduler accounting for scratch (no `ephemeral-storage` request is added).
- An opt-out: a tool cannot ask for no scratch.
- New wording for other pod failures.

## 3. Decisions

| # | Decision | Why |
|---|---|---|
| S1 | Always mounted, for every tool Job. | Unmodified tools don't know they need it. An emptyDir adds no network or privilege surface. |
| S2 | Mounted at `/tmp`. The coordinator sets `HOME=/tmp` and `TMPDIR=/tmp`, appended LAST to the container env. | Package managers and office tools write under `$HOME`. The manifest has no author env field. The env is built only by the coordinator: catalog `base_url_envs`, plus delegation, identity and service variables. Appending last makes these two win over any same-named operator `base_url_envs`; `HOME` and `TMPDIR` are documented as reserved. |
| S3 | An optional manifest field `scratch_mib`, an integer from 1 to 65536. When absent it defaults to 256. | Heavy and light tools differ. 256 MiB covers caches and temp files for most CLIs. |
| S4 | Operator ceiling `KUBECLAW_TOOL_SCRATCH_MAX_MIB`: strict digits, 1 to 65536, default 2048. It is parsed with the existing strict range-tuple pattern (`crates/coordinator/src/config.rs`, beside `KUBECLAW_BACKGROUND_JOB_MAX_SECONDS`). | Protects nodes by default, consistent with the other operator ceilings. |
| S5 | The effective size is `min(scratch_mib.unwrap_or(256), ceiling)`. A ceiling below 256 clamps the default too. | One rule, with no special case. |
| S6 | Above the ceiling: a WARN at registration, a clamp at dispatch. The value is stored unclamped. | The ceiling can change after registration, so the runtime clamp is needed anyway. This is the `background.deadline_seconds` precedent (`admin/validation.rs` `background_warnings`, `put_response` warnings). |
| S7 | Disk medium (the emptyDir default) with `sizeLimit: "<n>Mi"`. | tmpfs would count against the memory limit and turn large temp files into OOM kills. |
| S8 | A separate volume named `scratch`, appended AFTER the token volume (`volumes[0]` stays the token) and mounted on the tool container only. The workspace init container does not get it. | Keeps the workspace contract and existing indexes intact. |
| S9 | Exceeding scratch must never read as success. The kubelet evicts the pod; writes do not fail with ENOSPC unless the cluster enables `LocalStorageCapacityIsolationFSQuotaMonitoring`. The eviction is detected on both paths from the pod status (`Failed` + `Evicted`) and from the kubelet's `Evicted` Event on the pod (section 4.5). | A tool that traps SIGTERM and exits 0 with valid JSON, as `reference/tool-slow` does, would otherwise be reported as `Ok`. |
| S10 | Foreground eviction text: `killed: evicted (<kubelet message>)`, then the stderr tail. Background: the existing `BgObservation::PodLost`, whose text is `TOOL_POD_LOST`, "the tool's pod was lost". No enum change. | Background stays minimal: no churn in the supervisor, reconciler or fake runner. |
| S11 | No `ephemeral-storage` request. The docs say that `sizeLimit` is not a scheduler request, so many concurrent Jobs at the ceiling can overcommit node disk, and authors may set `resources.requests.ephemeral-storage` themselves. | Merging into author-supplied `resources` is error-prone. |
| S12 | The manifest cannot express "no scratch". | A private emptyDir is harmless (YAGNI). |
| S13 | Storage: migration `0054_tool_scratch.sql` adds `ALTER TABLE tool_manifest ADD COLUMN scratch_mib INTEGER NULL CHECK (scratch_mib BETWEEN 1 AND 65536)`. It is nullable, like `background_deadline_seconds`, and must round-trip through `registry get tool`. | Follows the per-field pattern. |
| S14 | Docs: tool-author-guide sections 1, 2 and 7; INSTALL operator variable; CHANGELOG `[0.1.0]`; PROJECT-STATE note. | Standing rules. |

## 4. Design

### 4.1 Manifest schema

`crates/proto/schemas/manifest-tool.schema.json` gains:

```json
"scratch_mib": {
  "type": "integer", "minimum": 1, "maximum": 65536,
  "description": "MiB of private writable disk at /tmp (HOME and TMPDIR point there). Default 256; capped by the operator's KUBECLAW_TOOL_SCRATCH_MAX_MIB."
}
```

It is not in `required`. `additionalProperties: false` stays.

### 4.2 Store

Migration `crates/store/migrations/0054_tool_scratch.sql`, as in S13. The registry row and view (`crates/store/src/registry.rs`) carry `scratch_mib: Option<u32>` in the upsert, the select column list and the row-to-struct mapping. The field goes everywhere `background_deadline_seconds` goes:
- the store's `registry.rs`, and `task.rs` if it builds rows;
- the coordinator's `turn/tools.rs` (the `ToolManifestRow` select), `turn/mod.rs`, `turn/approval.rs`, `gateway/credentials.rs`, `jobs/mod.rs`, `jobs/fake.rs` and `bin/kubeclaw-coordinator.rs`;
- the admin GET/view paths;
- every struct-literal constructor in test fixtures: `crates/coordinator/tests/{common/mod.rs, attachments_turn.rs, background_services.rs, background_jobs_runner.rs, seed_fixture_tool_background.rs}`, `crates/store/tests/{registry.rs, task.rs, migrations.rs}`, and the inline test modules.

`cargo build --workspace --all-targets` is the completeness check.

### 4.3 Config and admin

`KUBECLAW_TOOL_SCRATCH_MAX_MIB` lives in the coordinator config next to the background Job settings, using the same strict-digits range table (1..=65536, default 2048). It is passed to:
- the admin registry route, for the warning;
- the Job runner, for the clamp.

`admin/validation.rs` gains `pub fn scratch_warnings(scratch_mib: Option<u32>, ceiling: u32) -> Vec<String>`. It returns `["scratch_mib <n> exceeds the operator ceiling <m>; the tool will get <m> MiB"]` when `n > m`, and nothing otherwise. Its warnings join the PUT response's existing `warnings` exactly as `background_warnings` do, and the stored value stays `n`.

### 4.4 Pod spec

In `build_job_spec_with`, for every tool Job:
- volumes: after the token volume, `{"name": "scratch", "emptyDir": {"sizeLimit": "<eff>Mi"}}`, where `eff` is S5;
- the tool container's volumeMounts gain `{"name": "scratch", "mountPath": "/tmp"}`;
- the tool container's env gains `HOME=/tmp` and `TMPDIR=/tmp`, appended after every other entry;
- the init container (when present) is unchanged.

The "byte-identical spec for a no-workspace tool" comment at `k8s.rs:481-486` is deliberately superseded. Update it to say that every spec now carries the scratch volume. Update the existing unit assertions that count or index volumes, mounts and env to match.

### 4.5 Eviction detection

Amended 2026-10-25 after the cluster gate. Verified on Kubernetes v1.35.1: an evicted pod is `Failed` + `Evicted` only when the container is killed without a clean exit. A tool that traps SIGTERM and exits 0 (exactly `reference/tool-slow`) leaves the pod `Succeeded` with NO `reason`, NO message and NO `DisruptionTarget` condition, its container `terminated {exitCode: 0, reason: "Completed"}`. The only record of that eviction is a core/v1 Event on the pod (`type=Warning reason=Evicted`, message `Usage of EmptyDir volume "scratch" exceeds the limit "8Mi". `), emitted with the `Killing` event, before the container exits. There are therefore two detection routes: the pod status (below) and the Event. The Event route is `eviction_event_message(events, pod_name)`, fed by `Api::<Event>::list` with the field selector `involvedObject.name=<pod>,reason=Evicted`; it needs the coordinator's Role `coordinator-jobs` to grant `events: list`. A list error is logged at WARN and reads as "no event" (detection falls back to the pod status), so a coordinator upgraded before its RBAC does not fail tool calls. Foreground: when `wait_for_pod_exit` returns `Exited`, the Event is read and `with_eviction_event` turns it into `Evicted` (same exit code). Background: when `classify_background` returns `Finished` for a pod with a name, the Event is read and `finished_but_evicted` turns it into `PodLost`. `classify_background` stays pure.

A new pure function, `fn pod_evicted(pod: &Pod) -> Option<String>`, returns `Some(status.message or "")` when the pod's `status.phase == "Failed"` and `status.reason == "Evicted"`.

**Foreground.** `wait_for_exit_code`, which has one caller, changes its return type to:

```rust
enum PodExit { Exited { exit_code: i32, reason: Option<String> }, Evicted { exit_code: i32, message: String } }
```

On every poll it checks `pod_evicted` BEFORE `terminated_exit`, and returns `Evicted { exit_code: <terminated code or 137>, message }`. When `terminated_exit` returns a state, it re-reads the pod for a settle window of up to 3 s (every `POLL_INTERVAL`) until the phase is `Succeeded` or `Failed`, and checks `pod_evicted` again. The window exists because the kubelet can write the container's terminated state before the pod's Evicted reason. A pod still `Running` after 3 s, for example because another container keeps it alive, returns `Exited`.

`terminated_exit` itself is unchanged. The caller maps `Evicted` to `JobResult::Error { exit_code, stderr_tail: format!("killed: evicted ({message})\n{tail}") }`, whatever the exit code and stdout, and logs one WARN with the Job name and the kubelet message.

**Background.** `classify_background` returns `BgObservation::PodLost` for a pod for which `pod_evicted` is `Some`. The check sits after the `DeadlineExceeded` and Terminating checks and after the first pod is taken, before the main-state match; DeadlineExceeded keeps precedence. The supervisor logs one WARN with the kubelet message when it acts on an evicted pod.

**Accepted race.** If the supervisor observes a real terminated state before the Evicted reason lands, it returns `Finished`. For a scratch eviction the kubelet kills with grace 0, so the exit is 137 and the model reads `tool exited 137: ...`: still an error, never a success.

### 4.6 What the model and the author see

| Situation | Foreground | Background |
|---|---|---|
| Within scratch | unchanged | unchanged |
| Over `sizeLimit` | `killed: evicted (<kubelet message>)` | `the tool's pod was lost` (rarely `tool exited 137: ...`) |
| FS-quota-monitoring cluster | the tool's own ENOSPC handling | the same |

Eviction lands roughly 10 to 70 s after the limit is passed (kubelet volume stats plus the eviction monitor). It is not synchronous.

## 5. Error handling

- Schema refuses `scratch_mib` of 0, 65537, a float or a string, with the existing schema error.
- The migration's CHECK backs the schema.
- Config refuses an out-of-range or non-digit `KUBECLAW_TOOL_SCRATCH_MAX_MIB` at startup, like its siblings.
- An eviction is never a success (S9). Other failures keep their existing wording.

## 6. Security

- The emptyDir is per pod, private, deleted with the pod, and disk-bounded by `sizeLimit` and the operator ceiling. No network, capability or uid change.
- `HOME`/`TMPDIR` cannot carry secrets; their values are fixed.
- Mounting over `/tmp` hides any content an image baked there. An image's own `HOME` is overridden. Both are documented. Reference tools are distroless static binaries that do not read `HOME`.
- Node disk: see S11.

## 7. Testing

**Unit** (`crates/coordinator/src/jobs/k8s.rs` and the others named):
- Foreground and background specs carry the scratch volume after the token volume, the `/tmp` mount on the tool container only, and `HOME`/`TMPDIR` as the last env entries.
- The default is 256; an explicit value is used; a value above the ceiling is clamped; a ceiling below 256 clamps the default; the init container has no scratch mount; `volumes[0]` is still the token.
- Existing count and index assertions are updated.
- `pod_evicted` on live-shaped pod JSON: Failed+Evicted with a real terminated state; Failed+Evicted synthetic-only; Failed not evicted; Succeeded.
- Foreground interpretation of `PodExit::Evicted` gives the evicted error even with exit code 0 and valid JSON stdout.
- `classify_background` maps Evicted to `PodLost` (a new case beside case 8), and DeadlineExceeded still wins.
- `eviction_event_message` on live-shaped Event JSON: a matching kubelet `Evicted` Event gives its message trimmed; a `Killing` reason, another pod's name or a non-Pod kind gives none; a missing message gives `""`.
- `with_eviction_event`: an `Exited` pod plus an Event becomes `Evicted` (keeping the exit code); no Event or an already `Evicted` pod is unchanged; its result interprets as `killed: evicted (`.
- `finished_but_evicted`: a `Finished` background Job plus an Event is `PodLost`; otherwise unchanged.
- Schema accepts 1 and 65536, and refuses 0, 65537, 1.5 and `"8"`.
- Config bounds for the new variable (range-tuple test).
- `scratch_warnings` above, at and below the ceiling.

**Integration:**
- Postgres registry round-trip with `scratch_mib` set and absent, including the 0054 migration check in `crates/store/tests/migrations.rs`.
- Admin PUT above the ceiling returns the warning and stores the unclamped value; GET returns it.
- Spec construction is covered at unit level (the fake runner builds no pod spec).

**E2E** (foreground; vehicle `reference/tool-slow`): the vehicle gains an optional `scratch_bytes` argument. It:
- writes that many bytes to `$TMPDIR/scratch.bin`;
- creates `$HOME/.cache/` itself and writes a small file in it;
- when `hold_seconds` is given, holds the file for up to that long in 1 s steps;
- reports `{"scratch": {"tmpdir": .., "home": .., "written": n}}`.

Its existing SIGTERM handling is unchanged. Tests:

1. **Control.** Register a tool with no `scratch_mib`, then run it with `scratch_bytes` = 32 MiB and no hold. It succeeds and reports `tmpdir` and `home` = `/tmp` and `written` = 33554432.
2. **Eviction.**
   - Register the same image under another name with `scratch_mib: 8` and `timeout_seconds: 300`, then run it with `scratch_bytes` = 32 MiB and `hold_seconds` = 180.
   - Before sending the turn, the test records its start time (less a 5 s clock-skew margin) and deletes leftover Jobs of this tool.
   - Assert, within 20 s of the call returning, a kubelet `Evicted` Event on a pod of this tool dated at or after the start time (the load-bearing check; the Event outlives the Job), whose message contains `exceeds`; the call returns within 150 s; and the tool result contains `killed: evicted`. (Amended 2026-10-25 after the cluster gate: the original pod watch asserted a Failed+Evicted pod, which a tool that exits 0 on SIGTERM never produces; see 4.5.)
   - The test comment flags it as timing-sensitive and notes the FS-quota caveat. If it does not evict, run `kubectl describe pod` before changing any numbers.

**Docs pins:** a new `e2e/tests/docs_tool_scratch.rs` pins the docs facts, section-scoped, in the same style as `docs_tool_grants_task_progress.rs`.

## 8. Docs to amend

- `docs/tool-author-guide.md`:
  - section 1's "Files and environment" table gains `/tmp` (scratch), `HOME` and `TMPDIR` rows;
  - section 2 documents the `scratch_mib` field;
  - section 7 covers the scratch limits, the eviction texts and their timing, the FS-quota caveat, shadowed `/tmp`, the overridden `HOME`, the absent scheduler request, and `HOME`/`TMPDIR` as reserved names.
- `docs/INSTALL.md`: `KUBECLAW_TOOL_SCRATCH_MAX_MIB` with the operator variables, the node-disk note, and `HOME`/`TMPDIR` as reserved `base_url_envs` names.
- `CHANGELOG.md` `[0.1.0]`: one entry.
- `docs/PROJECT-STATE.md`: an un-numbered note, "implemented on `feat/tool-scratch`", changed to "merged to `v2`" at merge (done).

## 9. Open questions

None.

# v2 tool pod small items: declarable uid/gid and /dev/shm sizing

Date 2026-10-27. Branch `feat/tool-pod-small` off v2 @ 9f0b789e. This is item 5 of 5 in the tool-pod programme. It follows item 1
(`docs/specs/2026-10-25-v2-tool-scratch.md`), item 2 (`docs/specs/2026-10-25-v2-https-proxy.md`), item 3
(`docs/specs/2026-10-26-v2-tcp-entries.md`) and item 4 (`docs/specs/2026-10-26-v2-egress-profiles.md`).

## 1. Problem

A tool Job pod is built by `build_job_spec_with` (`crates/coordinator/src/jobs/k8s.rs`). Three of its fixed properties keep ordinary
tools from running:

- **The uid is a constant.** The pod `securityContext` hardcodes `runAsNonRoot: true`, `runAsUser`/`runAsGroup`/`fsGroup` 65532 and
  seccomp `RuntimeDefault` (`k8s.rs:831-841`). `runAsUser` overrides the image's `USER`, and the kubelet does not chown image layers. An
  image built for uid 1000 whose files are 0700 or 0750 owned by 1000 therefore fails with permission errors under 65532, and the
  author has no way to say "run me as 1000".
- **`/dev/shm` is whatever the runtime gives.** Nothing mounts it (a grep over `crates/` and `docs/` finds no hit), so a container gets
  the runtime default, 64 MiB. Chromium and other headless browsers crash or need `--disable-dev-shm-usage`; some scanners and
  databases use POSIX shared memory.
- **Two public-egress limits are undocumented as decisions.** The broker is IPv4-only and speaks `CONNECT` only, and earlier specs
  point at "item 5" for both. The pointer needs an answer, even if the answer is "not built".

This spec adds two manifest fields (`run_as`, `shm_mib`), one operator ceiling (`KUBECLAW_TOOL_SHM_MAX_MIB`) and two registration
warnings, and records the IPv6 and plain-HTTP decisions. Each is an interface, with no tool-specific logic in the product.

## 2. Goals and non-goals

Goals:
- A tool manifest may declare a non-root `run_as: {uid, gid}`. The Job then runs as that uid and gid, with `fsGroup` following the gid.
- A tool manifest may declare `shm_mib`. The Job then gets a memory-backed `/dev/shm` of that size, capped by the operator ceiling.
- Absent both fields, the Job spec is byte-identical to today's (a golden file pins it).
- The IPv6 and plain-HTTP decisions are recorded, with the failure modes and the workaround documented.

Non-goals:
- Any privilege change. `runAsNonRoot`, `readOnlyRootFilesystem`, `allowPrivilegeEscalation: false`, `drop: [ALL]` and seccomp
  `RuntimeDefault` never change.
- uid 0 and gid 0 (M3).
- An operator allowlist or range for uids (M4).
- Agent jobs and capability pods (M13).
- IPv6 or plain-HTTP egress through the broker (M10, M11).
- Parsing or defaulting `resources` (M9 warns; it does not validate).
- `hostIPC`, or any other way of sharing memory with the node.

## 3. Decisions

| # | Decision | Why |
|---|---|---|
| M1 | **`run_as` is a tool manifest field.** An optional object `{uid, gid}`, both required, `additionalProperties: false`. | A non-root uid is not a privilege: `runAsNonRoot` stays true, capabilities stay dropped, seccomp and the read-only root are unchanged. The uid only decides which image files the process can read. Inferring it from the image `USER` would need image pulls in the coordinator. An operator-only binding (the egress-profile shape) is ceremony for no security gain. |
| M2 | **One object, not two independent fields.** `run_as: {uid, gid}` mirrors `USER uid:gid`. | A uid without its gid is almost always a mistake (files are owned `uid:gid`); one object is one decision. |
| M3 | **Bounds: both integers, `1..=2147483647`.** uid 0 and gid 0 are rejected at registration. | uid 0 contradicts `runAsNonRoot`. gid 0 (the root group) would grant group access to root-group-owned image files, as OpenShift-style images rely on; start strict, because relaxing later is non-breaking and tightening is breaking. This is a known limitation: such an image is rebuilt with a non-zero gid group-owning its files. The upper bound is the largest `INTEGER` and keeps item 4's `ping_group_range` `0 2147483647` covering every declarable gid. |
| M4 | **No operator restriction on uids this cycle.** Documented. | Any non-root uid passes PSA `restricted`. Pods have no `hostPath`, and every emptyDir is per pod, so a uid collision across pods shares nothing. An operator range is additive later. |
| M5 | **Which ids follow.** `runAsUser = uid`, `runAsGroup = gid`, `fsGroup = gid`. Absent, 65532 for all three. | `fsGroup` must equal the running group, or the `0440` token Secret and the emptyDirs (workspace, scratch) become unreadable; this coupling is why the uid was a constant. The Secret volume is `defaultMode 0o440` (`k8s.rs:695`), group-readable only through `fsGroup`. |
| M6 | **The workspace init container follows the pod.** The pod-level `securityContext` is unchanged in shape, so the init container runs as the tool's uid. | The files it writes into the workspace must be owned by the tool's uid so the tool can modify them, exactly as today. Verified: the init container sets only `args: ["unpack-workspace", "<dir>/attachments"]` (`k8s.rs:735`) and no `command`, no `runAsUser`. The `unpack_workspace` function (`bin/kubeclaw-coordinator.rs:295`) writes with `create_new` mode 0644 then `fchmod` 0444, creates the directory with `create_dir_all`, and has no `chown`, `getuid` or 65532 reference. The coordinator image is distroless `:nonroot` with the binary at `/usr/local/bin` (world-executable); the pod `runAsUser` overrides the image `USER`. The workspace emptyDir is mode 0777, chowned to `fsGroup`. Nothing in the init path assumes 65532; the e2e (M14) proves it under uid 1000. |
| M7 | **`shm_mib` is a tool manifest field, with an operator ceiling.** An optional integer `1..=65536`. The ceiling is `KUBECLAW_TOOL_SHM_MAX_MIB`, strict digits `1..=65536`, default 1024. The value is stored as submitted, clamped at dispatch to `min(shm_mib, ceiling)`, and registration warns above the ceiling. | Exactly the scratch precedent (item 1, S3-S6): the author knows the tool needs shared memory, and the operator owns node memory. |
| M8 | **Mechanism and default.** When `shm_mib` is set: a volume `{"name": "shm", "emptyDir": {"medium": "Memory", "sizeLimit": "<n>Mi"}}` appended last (after `scratch`), and a mount at `/dev/shm` on the tool container only. When absent: no volume, the runtime's 64 MiB, a byte-identical spec. | The standard Kubernetes pattern. `hostIPC` is a host escape. Most tools need nothing, so the default stays unchanged. The ceiling default of 1024 MiB is above what Chromium wants (about 512 MiB to 1 GiB) and below the 2048 MiB scratch ceiling, because memory is scarcer than disk. |
| M9 | **Memory interplay is a registration warning, not a policy.** When `shm_mib` is set and the manifest has no `resources.limits.memory` (a JSON-pointer presence check on `/resources/limits/memory`, with no quantity parsing), registration succeeds with the warning `shm_mib is set but resources.limits.memory is not; /dev/shm pages count against the pod's memory and are bounded only by the node`. | tmpfs pages count against the container's memory limit; with no limit they are bounded only by the node. `resources` is free-form and unvalidated today (`manifest-tool.schema.json` line 14, copied verbatim at `k8s.rs:851`), so parsing quantities or auto-raising a limit is out of scope. Docs state "size the limit at least working set plus `shm_mib`". |
| M10 | **IPv6 public and `tcp` egress through the broker is NOT built.** Recorded as a limitation. | The justification test failed. A mixed A/AAAA destination already works through its IPv4 half (`pick_connect_dial`, `public.rs:318-340`); IPv6-only public services are rare. The broker is IPv4-only by construction, not by a blocklist: `Ipv4Net` types everywhere, `filter_dynamic_addrs` drops every `SocketAddr::V6` (`dynamic.rs:127-145`), and `dns_filter.rs` denies v6 literals and answers. There is no `::1`, `fc00::/7`, `fe80::/10` blocklist because v6 is never dialled. Supporting v6 is a type change across every broker filter, a new v6 SSRF blocklist (`::1`, `fc00::/7`, `fe80::/10`, `::ffff:0:0/96`, `64:ff9b::/96`, `2002::/16`) and a dual-stack e2e cluster (`e2e/harness-lib.sh:38` starts an IPv4 single-stack minikube): high cost, high SSRF risk, no scenario that demands it. Failure mode: an all-AAAA destination is refused with the audit reason `not_ipv4`; an IPv6 literal is refused as a malformed host. Workaround: an item-4 egress profile on a dual-stack cluster, where the operator's NetworkPolicy governs v6 (a weaker posture: it bypasses the broker and has no audit). |
| M11 | **Plain-HTTP public egress is NOT built.** Recorded as a limitation. | Two reasons. (1) Tools get only `HTTPS_PROXY` and the broker speaks `CONNECT`; plain HTTP needs a new absolute-form proxy interface (`HTTP_PROXY`, request rewriting, hop-by-hop header handling) that is a separate interface with its own design. (2) No scenario so far needs it. "Tamperable" is not the argument: `tcp` entries already carry plaintext. It is reversible: the absolute-form interface can be added later. Failure mode: an `http://` URL from a tool is unproxied, so its SYN is dropped by the NetworkPolicy and the call hangs until the client's connect timeout, with no clear error. Workaround: an item-4 egress profile, a weaker posture (it bypasses the broker and has no audit). A `CONNECT host:80` tunnel is possible today only if the operator lists 80 in a `public` entry's `ports` and the client sends `CONNECT` itself. |
| M12 | **Where the "not built" decisions are recorded.** This spec, INSTALL, the tool author guide and PROJECT-STATE. The "item 5" forward references in the public-egress, https-proxy, tcp-entries and egress-profiles specs point to this spec. | Those specs promise "item 5"; leaving the pointers dangling is a doc lie. |
| M13 | **Scope.** Existing registrations get NULL for the new columns and keep 65532:65532 and no `/dev/shm` volume. Agent jobs are out of scope (no uid surface; they are not tool pods). Capability pods are out of scope: operator-authored manifests already set their own uid (`docs/capability-author-guide.md:1024-1027`). | Default unchanged is the programme rule. |
| M14 | **E2E vehicle: extend `reference/tool-slow` with an `introspect` argument.** It prints uid, gid, supplementary groups, the `/dev/shm` size (`statfs`), whether it can write `/tmp` and the workspace, whether it can read the init container's `attachments/manifest.json` (and that file's owner uid), and the HTTP status of one broker GET made with its token. Registered twice, once with `run_as {1000, 1000}` and `shm_mib 128` and once default (the control). | `tool-slow` already reads `TMPDIR`/`HOME` for the scratch e2e and is built, loaded and registered by `e2e/build-images.sh` and `tool_scratch.rs`, so no new image, Dockerfile stage or manifest is needed. Vehicles exercise interfaces only. The broker GET with the token proves the token stays readable under the declared ids; the reported `groups` show `fsGroup` is the declared gid. |
| M15 | **The aggregate memory bound is documented, not enforced.** INSTALL states the worst case: the shm ceiling times the number of tool Jobs running at once, and names the bounds that exist. | See section 4.6. |

## 4. Design

### 4.1 Manifest (`crates/proto/schemas/manifest-tool.schema.json`)

```json
"run_as": {
  "type": "object", "additionalProperties": false, "required": ["uid", "gid"],
  "properties": {
    "uid": { "type": "integer", "minimum": 1, "maximum": 2147483647 },
    "gid": { "type": "integer", "minimum": 1, "maximum": 2147483647 }
  },
  "description": "Run the tool as this non-root uid and gid (fsGroup follows the gid). Default 65532:65532."
},
"shm_mib": {
  "type": "integer", "minimum": 1, "maximum": 65536,
  "description": "MiB of memory-backed /dev/shm. Default: the runtime's 64 MiB. Capped by the operator's KUBECLAW_TOOL_SHM_MAX_MIB."
}
```

Neither is in `required`; the root `additionalProperties: false` stays.

### 4.2 Store

Migration `crates/store/migrations/0055_tool_pod_small.sql` adds three nullable columns to `tool_manifest`:
- `run_as_uid INTEGER NULL` and `run_as_gid INTEGER NULL`, with a CHECK that both are NULL or both are set, and each is in `1..=2147483647`;
- `shm_mib INTEGER NULL CHECK (shm_mib BETWEEN 1 AND 65536)`.

`kubeclaw_store::registry::ToolManifest` gains `run_as: Option<RunAs>` (a new `RunAs { uid: u32, gid: u32 }` with
`deny_unknown_fields`, serialized exactly as the manifest object) and `shm_mib: Option<u32>`, both omitted from GET when absent.
`put_tool` writes the three columns (re-registering without them clears them, as `scratch_mib` does). Reads select
`CASE WHEN run_as_uid IS NULL THEN NULL ELSE jsonb_build_object('uid', run_as_uid, 'gid', run_as_gid) END AS run_as` as ONE
column, because `sqlx` implements `FromRow` for tuples of at most 16 and the row is already 14 wide (the two columns stay; only the
read folds them). The coordinator's `ToolManifestRow` gains `run_as: Option<RunAs>` and `shm_mib: Option<i32>` (both
`#[serde(default)]`, so a persisted background start serialized before this change still parses). The fields go everywhere
`scratch_mib` goes; `cargo build --workspace --all-targets` is the completeness check.

### 4.3 Config and admin

`KUBECLAW_TOOL_SHM_MAX_MIB` joins `BackgroundConfig::from_lookup` as `shm_max_mib: u32` (the strict-digits range table, where
`scratch_max_mib` already lives; default `DEFAULT_TOOL_SHM_MAX_MIB = 1024`). It reaches the admin route as
`AdminState.tool_shm_max_mib` (builder `with_tool_shm_max_mib`) and the runner as `K8sJobRunner::with_shm_max_mib`. INSTALL gets the
env-table row in the same task that adds the variable (`crates/coordinator/tests/docs_env_reference.rs` derives the list from the
source and fails otherwise).

`PUT /admin/registry/tools/:name` appends, after the scratch warning and in this order:
- `shm_mib {n} exceeds the operator ceiling {ceiling}; the tool will get {ceiling} MiB` when `shm_mib > ceiling` (nothing at equal);
- `shm_mib is set but resources.limits.memory is not; /dev/shm pages count against the pod's memory and are bounded only by the node` when `shm_mib` is set and `/resources/limits/memory` is absent or null.

Schema violations (uid 0, gid 0, a missing half, an extra key, `shm_mib` outside `1..=65536`) are the existing 400.

### 4.4 Pod spec (`build_job_spec_with`)

- The pod `securityContext` takes `runAsUser`, `runAsGroup` and `fsGroup` from `tool.run_as` when set, else 65532. Everything else in
  it is untouched. The comment at `k8s.rs:686-694` (the `0440`/`fsGroup` coupling) is updated to say the pair follows `run_as`.
- `build_job_spec_with` gains a 16th parameter `shm_max_mib: u32`, right after `scratch_max_mib`. `build_job_spec` (the 11-argument
  test wrapper) keeps its signature and passes `DEFAULT_TOOL_SHM_MAX_MIB`. Production calls it from `attempt_with` (foreground) and
  `start_bg` (background), both with the runner's ceiling, so the two paths cannot diverge.
- `effective_shm_mib(requested: Option<i32>, ceiling: u32) -> Option<u32>`: `None` for an absent (or non-positive) request, else
  `Some(min(n, ceiling))`.
- When `Some(n)`: append the `shm` volume after `scratch` and a mount `{"name": "shm", "mountPath": "/dev/shm"}` on the tool container
  only. The init container gets no mount.
- Egress-profile interplay: none. The ping sysctl range `0 2147483647` covers every declarable gid, and `NET_RAW` is independent of the
  uid (the image still needs `setcap`).

### 4.5 Verified in code

- **The token Secret is per Job, never shared across pods.** Foreground: `let secret_name = format!("kubeclaw-tool-token-{job_id}")`
  with a fresh `uuid::Uuid::new_v4()` per attempt (`k8s.rs:1439-1440`). Background: `bg_secret_name(task)` =
  `kubeclaw-bg-token-<task uuid>` (`k8s.rs:106`, used at `k8s.rs:2022`). So a mode-0440 Secret group-readable by a tool's chosen gid
  exposes nothing to another pod, and two tools declaring the same gid share no Secret.
- **The Secret is mounted `defaultMode: 0o440`** (`k8s.rs:695`) and the broker token, delegation and identity files are subPath mounts
  of it. They are readable by the tool only through `fsGroup`; M5 keeps `fsGroup` equal to the running gid.

### 4.6 Concurrency bounds on running tool Jobs

Checked in `config.rs` and `jobs/`:
- **Background Jobs have a cap.** `KUBECLAW_BACKGROUND_JOBS_MAX` (default 32, range `1..=1000`; `config.rs:559,573,590`) is enforced in
  `task_create` under an advisory lock by counting `task` rows with `source = 'job' AND status = 'running'`
  (`crates/store/src/task.rs:402-410`), so a restart cannot skew it. There is also a per-principal cap of 20 running tasks
  (`MAX_RUNNING_TASKS_PER_PRINCIPAL`, `task/mod.rs`).
- **Foreground Jobs have no cap.** Tool calls within one turn run sequentially (`turn/mod.rs:2275`), but turns of different users and
  conversations run concurrently with no global bound on how many foreground tool Jobs run at once. The `tool_invocation` quota is a
  rate, not a concurrency bound.
- So the aggregate worst case INSTALL states is: shm ceiling times (32 background Jobs plus the number of foreground tool calls in flight
  at once, which has no configured limit). At the 1024 MiB default that is 32 GiB for the background Jobs alone. The memory is bounded
  per pod only if the author sets `resources.limits.memory` (M9 warns when they do not), and in the node by the operator's own
  `ResourceQuota` / `LimitRange`, which the platform does not enforce.

## 5. Errors

| Case | Result |
|---|---|
| `run_as.uid` 0, `run_as.gid` 0, a missing half, an extra key | registration 400 (schema) |
| `shm_mib` outside `1..=65536` | registration 400 |
| `shm_mib` above the ceiling | stored, warning, clamped at dispatch |
| `shm_mib` set, no `resources.limits.memory` | stored, warning |
| `KUBECLAW_TOOL_SHM_MAX_MIB` not digits-only, or outside `1..=65536` | coordinator fails to start, naming the variable |
| image cannot run as the declared uid | the tool fails like any tool error (the author's problem; documented) |
| `/dev/shm` overrun | ENOSPC inside the tool (tmpfs), or an OOM kill if the memory limit is reached (documented) |
| all-AAAA destination, IPv6 literal | refused by the broker (M10) |
| `http://` URL from a tool | unproxied; hangs until the client's connect timeout (M11) |

## 6. Testing

- **Unit.**
  - Schema: a `run_as` accept/reject table (uid 0, gid 0, 2147483648, missing half, extra key, float, string) and `shm_mib`
    (1, 65536 accepted; 0, 65537, float, string refused).
  - Pod spec: the default spec is byte-identical (the existing golden `crates/coordinator/tests/golden/job-unprofiled.json` passes
    unedited); `run_as` sets all three ids and nothing else in the pod `securityContext`; the init container is covered by the pod
    level and its own context is unchanged; the shm volume and mount (exact JSON, last volume, tool container only); the clamp table;
    absent means no volume; both runner paths clamp with the runner's ceiling; an egress profile plus `run_as` and `shm_mib` composes.
  - Config parse and bounds; the warning texts; the serde defaults of the row and the store type.
- **Integration (Postgres fixture).** Store round trip and the migration CHECKs (both-or-neither, ranges, `shm_mib`); `admin_registry`
  PUT with `run_as`/`shm_mib` (stored, the two warnings, 400 on bad values, GET omits absent keys); the runner's captured Job spec.
- **E2E (`e2e/tests/tool_pod_small.rs`, vehicle `tool-slow:e2e`).** Two workspace tools registered with the `echo-passthrough`
  credential: `podsmall` (`run_as {1000, 1000}`, `shm_mib 128`) and `podsmallctl` (default, the control). Each is called with a PNG
  attachment so the init container runs. Assertions: the configured tool reports uid and gid 1000, 1000 in its groups, `/dev/shm`
  exactly 128 MiB, writes `/tmp` and the workspace, reads the init container's manifest owned by uid 1000, and gets HTTP 200 from the
  broker with its token (the token stays readable under the declared ids). The configured tool's gid and groups must not contain 65532, and the control's must (fsGroup is a supplementary group, so a broker 200 alone does not prove it follows the gid; the unit test pins fsGroup == gid). The control reports 65532, `/dev/shm` at most 64 MiB, and the same successes. A third
  call with `shm_mib 4096` reports exactly 1024 MiB (the ceiling clamp, end to end). Every test calls `ensure_control_plane()?;`
  first and restores the rows with a Drop guard. The cluster e2e is run by the controller.
- **Docs pins** (`e2e/tests/docs_tool_pod_small.rs`, file-only): the strings in section 7.

## 7. Docs

- `docs/tool-author-guide.md`: `run_as` and `shm_mib` in section 2 (the fields, bounds, defaults, the ceiling and the warnings); section
  1's line "The Job runs as uid 65532" amended; section 7 gains "### Declaring a uid" (what breaks for images built for other uids:
  files 0700/0750 owned by another uid; the gid-0 limitation; images that need root, a port below 1024 or a writable root fail
  regardless) and "### Shared memory" (shm counts against the memory limit; size the limit at least working set plus `shm_mib`; tmpfs
  ENOSPC); a "Known limits" note for IPv6 and plain HTTP with the failure mode and the egress-profile workaround.
- `docs/INSTALL.md`: the `KUBECLAW_TOOL_SHM_MAX_MIB` env-table row (added with the variable, Task 2), a "### Tool Job uid and shared
  memory" subsection (ceiling, the aggregate bound of section 4.6 with the bounds that exist, no operator uid restriction), and the
  IPv6 and plain-HTTP limitations with the failure modes and the egress-profile workaround (and that the workaround is a weaker
  posture).
- `CHANGELOG.md` `[0.1.0]`; `docs/PROJECT-STATE.md` note "implemented on `feat/tool-pod-small`" recording M10 and M11 as decided.
- Earlier specs: the "item 5" references in `2026-10-26-v2-egress-profiles.md` (lines 30, 31), `2026-10-25-v2-https-proxy.md` (30, 41)
  and `2026-10-26-v2-tcp-entries.md` (29) point to this spec; the public-egress spec's IPv6 non-goals (`:34`, `F4` at `:49`) get a
  pointer too.

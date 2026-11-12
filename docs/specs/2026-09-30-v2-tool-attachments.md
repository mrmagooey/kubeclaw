# KubeClaw v2 — Tool attachments (gap D-tattach, PROJECT-STATE risk 83)

STATUS: IMPLEMENTED (2026-09-30)

Base: `v2` @ `d5450fd4`. Binding authority: `docs/specs/2026-09-12-v2-architecture-design.md`
(§6.2, §6.5) and `docs/specs/2026-09-27-v2-attachments.md` (A1–A12, which this
spec extends — the blob store, ownership check and `owned_blobs`/`resolved`
plumbing it built are reused here unchanged). Decision log (binding, A1–A14 +
assembled design, two coherence-review rounds, round 2 `coherent: true`):
`.superpowers/sdd/gap-closure/tool-attachments-decision-log.md`. Research with
file:line facts: `tool-attachments-design-input.md` (same directory) — two of
its claims are wrong (tool calls run sequentially, not in parallel; its size
estimates are off); the reviews, and this spec, override it.

## 1. Why

PROJECT-STATE accepted risk 83 (R3): *"Tools see no attachments (R3).
`/workspace` materialisation for tool Jobs is unbuilt — a tool simply never
receives an attached file. A new injection mechanism (an init container, or a
per-turn volume) is a separate design."* `K8sJobRunner::build_job_spec`
already mounts an `emptyDir` at `inv.workspace` whenever
`tool.needs_workspace` is true (`crates/coordinator/src/jobs/k8s.rs:218-221`),
but nothing ever writes into it. This blocks the obvious use case: a tool
processing a file the user sent — e.g. a user attaches a photo and asks a
tool to read it.

## 2. Scope

In scope: a coordinator-owned init container that pushes the current turn's
owned attachments into the tool Job's existing `/workspace` `emptyDir`, gated
on the existing `needs_workspace` manifest flag, with caps, fail-closed
failure handling, and a model-facing hint.

Out of scope (A13, §8 below): tools returning files back into the
conversation; attachments from earlier turns; parallel tool-call batches
(the turn loop dispatches tool calls sequentially today — see A13).

## 3. Decisions

| # | Decision | Why |
|---|---|---|
| A1 | **Delivery mechanism:** the coordinator *pushes* bytes into a new, coordinator-owned init container, `kubeclaw-workspace-init`, over the same `Api::attach` primitive `attach_and_feed_stdin` already uses for the main "tool" container — never a pull initiated from inside the pod. | The shared workload `NetworkPolicy` (`deploy/base/networkpolicy.yaml`'s "Fix B") keeps T3 off the coordinator entirely (no path to `:9001`, or any coordinator port, from any T3 pod — NetworkPolicy selects pods, not containers within a pod, so an init container in a T3 pod gets the identical egress rule as the main container). Every pull-based option (a short-lived fetch token, a signed URL, the tool fetching on demand) requires opening that port to the T3 tier, undoing Fix B. A push over the Kubernetes attach API needs no new network surface at all: it rides the same authenticated channel (coordinator → apiserver) that already feeds the main container's stdin. |
| A2 | **Which tools get attachments:** only tools whose manifest already sets `needs_workspace: true` — no new schema field. A tool without it gets no init container and an unchanged Job spec. | Fail closed and opt-in. The field's only existing meaning ("mount an empty `emptyDir` at `/workspace`") is exactly what this delivers content into; nothing today relies on `needs_workspace: true` meaning "empty scratch space, never attachments." |
| A3 | **Which attachments:** all of the current turn's `owned_blobs` (the same set `on_attachment` already receives, `turn/mod.rs:729-757,875`) — never a model-chosen subset, never an earlier turn's attachments. | Mirrors `on_attachment`'s existing, already-reviewed scoping exactly. No id-reference convention exists for a model to name one attachment; inventing one is unneeded machinery. Bounded by construction: the blobs arrived with *this* message on *this* channel instance, and the tool call itself already passed step-9 re-authorization. |
| A4 | **On-disk layout:** `<inv.workspace>/attachments/<index>-<sha256[0..16]>.<ext>` (one file per attachment, `index` = 0-based position in `owned_blobs` order, `ext` derived from the mime type — see §4) plus `<inv.workspace>/attachments/manifest.json`, a JSON array of `{"path","mime","size","sha256"}` objects in the same order (§5). The coordinator generates every path and filename itself; no channel- or model-supplied string is ever used as a path component. `ToolInvocation`/`tool-invocation.schema.json` is byte-for-byte unchanged (still `additionalProperties: false`) — a tool simply looks under `/workspace` as architecture §6.2 already documents. | No path-traversal surface by construction (nothing untrusted ever reaches a path). Zero contract change for third-party tool authors. |
| A5 | **Init container image, command, and hardening:** the coordinator's own release image, at the exact tag/digest it itself runs (threaded via config, A14), running `kubeclaw-coordinator unpack-workspace <inv.workspace>/attachments` (a new subcommand on the existing binary — `args` only, no `command` override, since the image's `ENTRYPOINT` is already `/usr/local/bin/kubeclaw-coordinator` with no `CMD`). Container `securityContext` is identical to the main "tool" container's: `readOnlyRootFilesystem: true`, `allowPrivilegeEscalation: false`, `capabilities.drop: ["ALL"]` (pod-level `runAsNonRoot`/`runAsUser: 65532`/`runAsGroup: 65532`/`fsGroup: 65532`/`seccompProfile.type: RuntimeDefault` already covers both containers). It mounts only the shared `workspace` volume — no token Secret, no `base_url_envs`, no env at all. `resources` is `{"requests":{"cpu":"200m","memory":"128Mi"},"limits":{"cpu":"200m","memory":"128Mi"}}` (R-TA3), fixed constants independent of `tool.resources`. | A first-party, already-reviewed binary; no third-party image, no tar/archive-format dependency (none exists in `Cargo.lock` today) for a fixed-shape stream only the coordinator itself ever writes. `distroless/static-debian12:nonroot`'s built-in UID is 65532, identical to the tool Job's `runAsUser` — no UID reconciliation needed. Withholding every credential/secret from this container means a compromised `unpack-workspace` binary (there is none; it is coordinator-authored) still has nothing to steal and no network path to exfiltrate over even if it did. Requests == limits on every field, on every container including this one, is required for Kubernetes to grant a pod `Guaranteed` QoS — the only documented way in this codebase to protect a workload from eviction under memory pressure (`e2e/manifests/conduit.yaml`'s own comment). Without an explicit, equal-requests-equal-limits `resources` stanza here, adding this init container would silently downgrade any `needs_workspace: true` tool that itself declares `Guaranteed`-shaped `resources` down to `Burstable`. |
| A6 | **Failure handling:** any failure — attach, feed, a corrupt frame, a sha256 mismatch, the init container exiting non-zero or terminating before it ever ran, or the new feed timeout (A11) — fails *that tool call* with an opaque tool error the model sees (`"tool exited N: <stderr tail>"`, the same shape `interpret_completion` already produces for the main container), plus a Debug-escaped coordinator log line and the A8 audit line. The main "tool" container never starts with a partial `/workspace`, because Kubernetes guarantees init containers run to completion, in order, before any main container starts, and `backoffLimit: 0` + `restartPolicy: Never` (already set, already tested) mean a failed init container fails the pod once, with no unfed retry. | Fail closed; the model sees an ordinary tool failure, never silence or partial data. |
| A7 | **Caps (new, not a reuse of any existing cap — none exists today):** `WORKSPACE_MAX_ATTACHMENTS: usize = 8` and `WORKSPACE_MAX_BYTES: usize = 20 * 1024 * 1024` (20 MiB, the summed *decoded* byte size), checked in the coordinator **before any Job is created** for that call. Breaching either fails only that tool call with a fixed opaque message naming the breached limit's own value (`"attachments exceed the tool workspace limit (8 files)"` / `"attachments exceed the tool workspace limit (20971520 bytes)"`), not a truncation — no partial materialisation is attempted. The emptyDir's `sizeLimit` is set to the summed byte total plus 1 MiB headroom whenever the attachment set is non-empty (a backstop; kubelet enforcement of `emptyDir.sizeLimit` is periodic, not instantaneous, so the coordinator's own pre-Job cap is the authoritative bound, not this). | Bounded and fail-closed by code we write, not by hoping eviction fires in time. 20 MiB is looser than the research doc's original 8 MiB suggestion; medium confidence — recorded as accepted risk 98 (§7) that an ordinary multi-photo message can still exceed it. |
| A8 | **Audit:** one `tracing::info!` line per successful materialisation — job name, tool name, turn id, attachment count, total bytes, and the sha256 list (never content) — emitted right after the init container is fed, mirroring the existing Debug-escaped-log convention (no new DB table). | Traceability of which bytes reached which untrusted-adjacent pod. |
| A9 | **Tests** — see §6. | Three levels, each refusal with a positive control, per project convention. |
| A10 | **Docs** — see §9. | Constraints. |
| A11 | **Attach mechanics:** `attach_and_feed_stdin` gains an explicit `container: &str` parameter and a plain `bytes: &[u8]` payload (kube-rs's `AttachParams.container` only auto-resolves when there is exactly one entry in `pod.spec.containers` — it never looks at `initContainers` — so attaching to the new init container by name requires this; the existing main-container call passes `"tool"`, unchanged in behavior). A new `wait_for_init_container` poll (mirroring `container_has_really_run`/`terminated_exit`'s discriminator, generalized to look up a named entry in `status.initContainerStatuses` instead of indexing `status.containerStatuses[0]`) returns as soon as the init container is **Running** (success: attach and feed it next) *or* **Terminated** (immediate failure — captured via `pods/log` scoped to that container name, mapped straight to `JobResult::Error` with its real exit code and log tail, never left to loop out the full outer timeout). The feed itself (attach + write + close) is wrapped in a new named `WORKSPACE_FEED_TIMEOUT = Duration::from_secs(30)`, independent of the per-attempt outer timeout, so a hang specifically in the push (as opposed to Kubernetes failing to schedule the pod at all, still bounded only by the outer timeout, unchanged) gets its own clearly-attributable failure. | Both are implementation facts the chosen mechanism cannot work without; the Terminated fast-fail avoids silently burning a tool's entire timeout budget on every init-container misconfiguration and reporting it as an indistinguishable timeout. |
| A12 | **What the model is told:** for a `ToolSource::Registry` tool with `needs_workspace: true`, `visible_tool_list` appends one fixed sentence to the description the model sees: *"This tool can read files attached to the user's current message."* Deterministic, manifest-derived (not turn-dependent), one `if` at the exact call site that already has `row.needs_workspace` in scope (`turn/tools.rs`). | Without it, whether the model ever calls a workspace-enabled tool when a user attaches a photo depends entirely on each tool author's own free-text description. One fixed, testable sentence removes that dependency. |
| A13 | **Explicitly out of scope:** (1) a tool returning files back into the conversation; (2) a tool call seeing an *earlier* turn's attachments (A3 scopes to the current message only, mirroring `on_attachment`'s and the LLM prompt's own history policy); (3) parallel tool-call batches — the turn loop dispatches `tool_calls` in a plain sequential `for` loop today (`turn/mod.rs:1026`, with its own comment: *"a model emitting parallel tool calls is a stated but unbuilt upgrade path, not something either JobRunner impl exercises yet"*) — so this spec does not have to decide how two concurrent Jobs would share (or duplicate) one feed; each gets its own `/workspace/<turn_id>` emptyDir regardless, so nothing here would need to change when that upgrade lands. | Scope control; each is recorded as future work, not silently dropped. |
| A14 | **How the coordinator learns its own image:** a new required config value, `KUBECLAW_WORKSPACE_INIT_IMAGE`, threaded exactly like `KUBECLAW_RESTRICTED_DNS_IP`/`dns_ip` — a plain `CoordinatorConfig` field, read once at startup, passed into `K8sJobRunner::new`, with no apiserver self-lookup or downward-API env var. Missing ⇒ startup fails fast (`CoordinatorConfig::from_env` returns `Err`). `deploy/base/coordinator.yaml` sets it to the literal string already used for the coordinator container's own `image:` field (`kubeclaw-coordinator:e2e` in base/e2e — already identical by construction, no extra wiring needed there). `deploy/overlays/production/kustomization.yaml` gains a `replacements` entry that copies the coordinator Deployment's own (already `images:`-transformer-rewritten) `image` field into this env var's `value` — **required** because kustomize's `images:` transformer only rewrites container `image:` fields, never arbitrary env var string values, so without this the production render would silently drift the two apart the moment an operator sets a real registry/tag. An `e2e/tests/install_render.rs` guard renders both `deploy/overlays/production` and `e2e/manifests` and asserts the coordinator container's `image:` value and its `KUBECLAW_WORKSPACE_INIT_IMAGE` env value are textually identical in each. | Explicit and testable, no apiserver self-lookup. The `replacements` wiring is the one non-obvious piece: "set them equal in both places" is not self-maintaining across kustomize's `images:` transformer without it. |

## 4. Framing format (the coordinator → init-container wire, A1/A5)

A new shared module, `crates/coordinator/src/workspace_frame.rs`, is the single
source of truth for this format — used by **both** the encoder
(`K8sJobRunner`, which builds the stream) and the decoder (the
`unpack-workspace` subcommand, which consumes it), since both sides are the
same Rust crate. There is exactly one place this byte layout is defined, so
the two ends cannot drift.

Stream = one frame per attachment, in `owned_blobs` order, then stdin closed
(EOF is the terminator — no count, no sentinel frame):

```
repeat for each attachment:
  u32, big-endian         header_len
  header_len bytes        UTF-8 JSON: {"mime":"<mime>","size":<u64>,"sha256":"<64-hex-char lowercase>"}
  u32, big-endian         body_len     (must equal the header's "size")
  body_len bytes          raw file bytes (never base64 — avoids the 4/3 inflation
                                          and a buffered JSON array of a 20 MiB cap)
```

Decoding (`unpack-workspace`) validates, per frame, in order: the header
parses as the three-field JSON object above; `body_len == header.size`; the
decoded body's own sha256 equals `header.sha256` exactly (case-insensitive
compare against the lowercase-hex form). Any violation — a short/truncated
read, malformed header JSON, a size mismatch, a sha256 mismatch, or a
filesystem write failure — writes a one-line message to stderr and exits
non-zero (code 1); the stream is not read into a half-written workspace: files
and `manifest.json` are only written once the entire stream has decoded
cleanly, with `manifest.json` written last. A stream that is already at EOF on
the very first read (zero frames) is valid: it writes an empty
`manifest.json` (`[]`) and exits 0 — this is what the init container's own
unit tests exercise directly, independent of §3's A2/A7 gating decision
of *when* the coordinator chooses to invoke it with zero attachments.

Extension mapping (`<ext>` in A4's path), a fixed small map reusing
`blob.rs`'s own allow-listed mime set (`ALLOWED_IMAGE_MIME`,
`crates/coordinator/src/blob.rs:43`, plus `audio/*`): `image/png → png`,
`image/jpeg → jpg`, `image/gif → gif`, `image/webp → webp`; any `audio/<sub>`
→ `<sub>` sanitized to `[a-z0-9]` lowercase, or `bin` if that sanitization
leaves nothing. Every other mime (reachable only if a future caller widens
`blob.rs`'s own allow-list without updating this map) also falls back to
`bin` — never a hard error, since the extension is cosmetic, not
load-bearing for any later lookup (the manifest's own `path` field is what a
tool actually opens).

## 5. `manifest.json` shape (A4)

A JSON array, one object per attachment, in `owned_blobs` order:

```json
[
  {
    "path": "/workspace/turn-00000001/attachments/0-a1b2c3d4e5f60708.png",
    "mime": "image/png",
    "size": 71,
    "sha256": "a1b2c3d4e5f60708...<64 hex chars total>"
  }
]
```

`path` is the absolute path as the main "tool" container will see it (both
containers mount the identical `workspace` `emptyDir` at the identical
`inv.workspace` path, so the init container's own view of the path it just
wrote is exactly what the tool reads). Every file (including
`manifest.json` itself) is written with mode `0444` (read-only — the tool
container never needs to modify an attachment it was handed).

## 6. Job spec changes (`build_job_spec`, `crates/coordinator/src/jobs/k8s.rs`)

`build_job_spec` gains two parameters: `workspace_init_image: &str` and
`workspace_attachments_total_bytes: Option<u64>` (`None`/absent when this
call has no attachments to deliver — the common case even for a
`needs_workspace: true` tool). When `Some(total)`:

- the existing `workspace` `emptyDir` volume gains `"sizeLimit":
  (total + 1 MiB).to_string()` (a bare byte count is a valid Kubernetes
  quantity — no suffix needed);
- a second container, `kubeclaw-workspace-init` (A5's exact name — also the
  constant `jobs::WORKSPACE_INIT_CONTAINER_NAME`), is added to
  `template.spec.initContainers` (a new top-level array; nothing is added to
  `initContainers` otherwise), with `args: ["unpack-workspace",
  "<inv.workspace>/attachments"]`, `stdin: true`, `stdinOnce: true`, the
  hardened `securityContext` from A5, and a single `volumeMounts` entry for
  `workspace` at `inv.workspace` (the identical mount the main container
  already declares).

When `workspace_attachments_total_bytes` is `None` (no attachments, or
`needs_workspace: false`), the Job spec is **byte-identical to today**: no
`initContainers` key, no `sizeLimit`. This is what keeps A6's fail-closed
story free: a tool call with no attachments this turn never runs the new
code path at all, so it cannot regress.

The main "tool" container's own name is pinned as a new constant,
`jobs::TOOL_CONTAINER_NAME = "tool"` (previously an inline literal in two
places) — used by both `build_job_spec` and the new, explicit
`attach_and_feed_stdin` call for the main container (A11), so the two can
never independently drift.

## 7. Tests

**Unit** (`crates/coordinator/src/workspace_frame.rs`):
- `encode_frames` followed by `decode_frames` round-trips an attachment list exactly (bytes, mime, sha256, size);
- `decode_frames` on zero bytes of input returns an empty list (positive control for "no attachments" being valid, not an error);
- a corrupted body (one flipped byte) is rejected by the sha256 check;
- a `body_len` that disagrees with the header's `size` is rejected;
- a truncated stream (EOF mid-header, mid-body) is rejected, not silently treated as "done";
- the extension-mapping function never produces a `/` or `..` for any input, including an unlisted mime (defense in depth — the coordinator never takes a path from anything untrusted, but this still pins the property directly rather than only by construction).

**Unit** (`crates/coordinator/src/bin/kubeclaw-coordinator.rs`'s `unpack-workspace` handler, exercised against a `tempdir()` — no real cluster): a normal `{mime,size,sha256}` × N stream writes exactly those N files (0444) plus a correct `manifest.json` (0444); zero attachments writes only an empty-array `manifest.json` and exits 0; any of `decode_frames`'s rejections above surfaces as a non-zero exit with a one-line stderr message naming the failure class.

**Unit** (`crates/coordinator/src/jobs/k8s.rs`'s existing `spec_tests` module, extended): a `needs_workspace: true` tool with `Some(total_bytes)` adds `kubeclaw-workspace-init` to `initContainers` with the shared `workspace` volume mount, the hardened `securityContext` (identical to the main container's, no extra privilege for the coordinator's own image), and the `sizeLimit`; `None` (no attachments, or `needs_workspace: false`) adds neither `initContainers` nor a `sizeLimit` — the Job is identical to today's `needs_workspace_false_mounts_no_workspace_volume`/`needs_workspace_true_mounts_an_emptydir_at_workspace` tests' own assertions, now also checked with `needs_workspace: true` and `attachments: None`, which is the actual regression guard (today's two existing tests never exercised "needs_workspace true AND no attachments"). The existing pod/workload-label and `kubeclaw.io/tier`/serviceAccount/`automountServiceAccountToken` tests are re-run with the init container present and asserted unchanged — the NetworkPolicy regression guard: the added container must never change the pod's own selectors.

**Unit** (`crates/coordinator/src/turn/workspace.rs`, new): `build_workspace_attachments` returns exactly `owned_blobs` (decoded from `resolved`) when under both caps; returns `Err` naming the attachment-count ceiling when `owned_blobs.len() > WORKSPACE_MAX_ATTACHMENTS` (positive control: `WORKSPACE_MAX_ATTACHMENTS` items still succeeds); returns `Err` naming the byte ceiling once the running decoded sum crosses `WORKSPACE_MAX_BYTES` (positive control: exactly at the ceiling succeeds); empty `owned_blobs` returns `Ok(vec![])` with no decode work attempted.

**Unit** (`crates/coordinator/src/turn/tools.rs`): a `needs_workspace: true` registry row's `VisibleTool.description` carries the fixed A12 sentence appended to the manifest's own description; `needs_workspace: false` is unchanged (positive control — proves the sentence is conditional, not always appended).

**Integration** (real Postgres, `FakeJobRunner` extended — see below):
- a turn with an owned image attachment and a `needs_workspace: true` registry tool passes exactly that attachment (sha256, mime, decoded bytes) through to `FakeJobRunner`'s newly-recorded call; a `needs_workspace: false` tool called in the *same* turn receives an empty attachment list (positive control proving the gate is the manifest flag, not merely "this turn had attachments");
- a tool call that fails step-9 re-authorization never reaches `build_workspace_attachments` at all (same ordering `run_one_tool_call` already enforces for the call itself);
- breaching `WORKSPACE_MAX_ATTACHMENTS`/`WORKSPACE_MAX_BYTES` surfaces as a clean `isError: true` tool result to the model (never a raw `?`-propagated turn failure), with the turn otherwise completing normally — the LLM-visible history and `on_attachment` hook payload for the same turn are unaffected (they are built from `owned_blobs`/`resolved` directly, never through this cap).

`FakeJobRunner` (`crates/coordinator/src/jobs/fake.rs`) gains a
`received: Arc<Mutex<Vec<(String, Vec<WorkspaceAttachment>)>>>` (tool name,
attachments) recorded on every `run()` call regardless of the canned result,
with a `received_for(&self, tool: &str) -> Vec<Vec<WorkspaceAttachment>>`
accessor — this is what the integration tests above assert against, with no
real cluster.

**E2E** (`e2e/tests/attachments.rs`, extending its existing structure):
- a new reference tool, `reference/tool-workspace-read` (mirrors
  `reference/tool-http-get`'s shape: reads the `ToolInvocation` from stdin,
  needs no credential/base-URL), that reads `<workspace>/attachments/
  manifest.json` if present (an absent file is treated identically to an
  empty array — the tool never distinguishes "no init container ran" from
  "it ran and found nothing"), and returns one `{"type":"text","text":"saw
  <mime> <sha256>"}` content block per entry, or `"saw 0 files"` if empty;
  registered with `needs_workspace: true` (`e2e/tests/support/mod.rs` gains
  a seeding helper that sets it — see the plan's Task 5);
- channel-http posts the existing `ONE_PIXEL_PNG` fixture with text; the
  model (`fake-llm`) calls `tool_workspace_read`; the reply shows the PNG's
  real sha256 — proving bytes actually reached a file the tool read, not
  merely that a file existed;
- positive control: the same turn's `fake-llm` reply (from the ordinary
  attachment path, already covered by `2026-09-27-v2-attachments.md`'s own
  e2e) still shows the image block too — proves this milestone didn't
  regress the existing LLM-image path while adding the tool path;
  negative control: the identical fixture and turn, but the tool registered
  with `needs_workspace: false`, reports `"saw 0 files"` — the manifest
  flag, not the image attachment's presence, gates delivery;
- the existing `t1_can_reach_coordinator_blob_port_t3_cannot` test is
  unmodified and still passes with the init container landing in other
  tool Jobs in the same suite run — the NetworkPolicy regression guard at
  the e2e level (no selector/label on any T3 pod changed by this feature);
- `e2e/tests/install_render.rs` gains A14's image-equality guard (§3's A14
  row) for both `deploy/overlays/production` and `e2e/manifests`.

**Mutation checks** (one atomic mutate/run/restore per property, per
constraints):
- remove the sha256 check in `decode_frames` → the corrupted-body unit test
  must fail;
- remove the `WORKSPACE_MAX_BYTES` check in `build_workspace_attachments` →
  the byte-ceiling integration test must fail;
- remove the `needs_workspace` gate in `build_job_spec` (always add the init
  container) → the "needs_workspace: false" unit test (no `initContainers`)
  must fail;
- skip emitting A12's sentence → the `tools.rs` description unit test must
  fail.

## 8. Accepted risks (continuing PROJECT-STATE numbering from 98 — 97 is
taken by the 2026-09-27 audit's record-only items; D3, `gap/d3-ws`, claims
92–96 on its own unmerged branch)

- **98.** `WORKSPACE_MAX_ATTACHMENTS = 8` / `WORKSPACE_MAX_BYTES = 20 MiB`
  can block a legitimate multi-file message: a user sharing several
  full-resolution photos (each up to the existing 5 MiB per-attachment
  ceiling) in one message can exceed 20 MiB with as few as 4-5 files, well
  under the 8-file count cap, and that specific tool call then fails with
  an opaque limit error — the LLM and `on_attachment` paths for the same
  message are unaffected. A deliberate, medium-confidence product
  trade-off (looser than the research input's original 8 MiB suggestion);
  tune the two constants later if real usage shows this binds often.
- **99.** The init container's image is the coordinator's own release
  image, running inside an untrusted-adjacent (not untrusted — it is
  coordinator-authored, with no secret, no service-account token, no
  network reachability at all) T3-labelled pod. If the Job spec's
  `command`/`args` for this container were ever misconfigured to omit the
  `unpack-workspace` subcommand, the full coordinator server binary would
  attempt to start inside that pod — a hang or crash bounded by the Job's
  own timeout, never a credential leak (the init container is given none to
  leak). Mitigated by a unit test pinning the exact `args` `build_job_spec`
  emits for this container.
- **100.** The init-container-Running wait and the new
  `WORKSPACE_FEED_TIMEOUT` bound the *feed* step specifically; a pod that
  Kubernetes never schedules at all (no node, stuck image pull) is still
  bounded only by the existing per-attempt outer timeout, exactly as the
  main container's own `wait_for_pod` already is today — no worse than
  existing behavior, but not independently tunable from the main
  container's wait.

## 9. Out of scope

A13 (§3): a tool returning files back into the conversation; a tool call
seeing an earlier turn's attachments; parallel tool-call batches sharing or
duplicating one feed (the turn loop has no parallel dispatch to share
between yet).

## 10. Docs

- `docs/specs/2026-09-12-v2-architecture-design.md` §6.2/§6.5: an "Amended
  2026-09-30" note pointing at this spec, replacing §6.5's "NOT BUILT as of
  the attachments milestone, R3" parenthetical and its longer 2026-09-27
  amendment paragraph's own "out of scope here" sentence with "built; see
  this spec" and a one-line summary (opt-in via `needs_workspace`, pushed by
  a coordinator-owned init container, capped at 8 files / 20 MiB).
- The tool contract documentation (wherever `crates/proto/schemas/
  tool-invocation.schema.json` and `manifest-tool.schema.json`'s
  `needs_workspace` field are documented for third-party tool authors —
  architecture §6.2/§6.4, and any standalone contract doc under `docs/`):
  the `<workspace>/attachments/manifest.json` shape (§5 above) as the
  documented way a tool discovers what was materialised, since the
  `ToolInvocation` JSON itself never changes.
- `docs/PROJECT-STATE.md`: mark risk 83 **RESOLVED** with a pointer to this
  spec; add accepted risks 98–100 (§8) under a new "From the tool
  attachments gap-closure milestone" heading; update the status row and
  current test counts once run.

## 11. Implementation deltas

Rulings and fix-round changes, made during Tasks 0–5, that deviate from
or add detail to the design text above (§3's decision table). Recorded
here rather than silently left as an unexplained diff between spec and
code.

- **R-TA2 — the two caps are defined once, in `workspace_frame`, not
  redefined in `turn/workspace.rs`.** §3's A7 names
  `WORKSPACE_MAX_ATTACHMENTS`/`WORKSPACE_MAX_BYTES` without saying which
  module owns them; the plan assumed `turn/workspace.rs` would. They are
  instead `pub const`s in `crates/coordinator/src/workspace_frame.rs`
  (the encoder/decoder's own shared module, §4), imported from there by
  both `turn::workspace::build_workspace_attachments` (the authoritative,
  pre-Job enforcement point) and the decoder itself. The decoder enforces
  the same two numbers again on the wire, independently, as defense in
  depth — a `decode_frames` caller that is only memory-safe because its
  only caller today is the coordinator's own well-behaved encoder is one
  assumption away from not being memory-safe at all. One definition, two
  enforcement points, so the pipeline's two sides cannot drift to
  different numbers.
- **R-TA3 — the init container has an explicit, fixed `resources`
  stanza:** `requests == limits`, `cpu: "200m"`, `memory: "128Mi"`, not
  present in §3's original A5 text. Found at T2's quality review:
  Kubernetes computes `Guaranteed` QoS over every container in a pod,
  init containers included, so adding this container with no `resources`
  stanza would have silently downgraded any `needs_workspace: true` tool
  that itself declares `Guaranteed`-shaped `resources` down to
  `Burstable`. Fixed constants, independent of `tool.resources` — this
  container's own workload (decode a stream already capped at
  `WORKSPACE_MAX_BYTES`, plus a fixed coordinator-binary footprint) has
  nothing to do with whatever the tool itself declares.
- **R-TA4 — workspace-prep failures are a per-call opaque error, not a
  turn-ending one.** §3's A6 describes "fails that tool call with an
  opaque tool error" but didn't pin the mechanism. `wait_for_init_
  container` erroring, `WORKSPACE_FEED_TIMEOUT` elapsing, or
  `attach_and_feed_stdin` failing outright are all caught in
  `jobs/k8s.rs` and turned into an ordinary `JobResult::Error` (fixed
  `exit_code: 1`, `stderr_tail: "the tool's workspace could not be
  prepared"`, real cause Debug-escaped to the server log only) — the
  same per-call shape as any other tool failure, never `?`-propagated
  out of the attempt. The init container's own `Terminated` state (a
  real exit code and log tail) takes a separate path, through the
  existing `interpret_completion`, which produces the ordinary `"tool
  exited N: <stderr tail>"` shape. `wait_for_pod`'s own pre-existing
  error posture — turn-ending, via `?` — is unchanged; only the new
  workspace path is per-call. **Superseded 2026-10-01 by
  `gap/followups-g1b`:** main-container infrastructure failures now fail
  only that tool call, not the turn — see `docs/PROJECT-STATE.md`'s
  "`wait_for_pod`'s own error posture, UPDATED (fix round 1)" note (§5j).
- **R-TA5/R-TA6 — the e2e forced-failure test exercises the Terminated
  path, not the literal opaque sentence.** The plan expected an e2e test
  forcing a workspace-prep failure to see the fixed `"the tool's
  workspace could not be prepared"` text. The only available forcing
  mechanism — swapping the coordinator-wide
  `KUBECLAW_WORKSPACE_INIT_IMAGE` to a non-coordinator image
  (`curlimages/curl`) and restarting the Deployment — makes the init
  container exec `curl unpack-workspace <path>`, which curl rejects
  near-instantly; `wait_for_init_container`'s poll loop observes it
  already `Terminated` essentially every time, so the test deterministically
  takes the real-exit-code `"tool exited ..."` branch instead. It asserts
  that common wrapper and that the turn completes with the call's success
  text absent — a real, deterministic failure mode that satisfies A6's
  actual contract. The narrower fixed-sentence branch (an outright attach
  failure or the 30s feed timeout) is covered without a cluster by
  `jobs/k8s.rs`'s own unit tests around `workspace_failed`.
- **R-TA7 — `fake-llm`'s explicit `CALL_TOOL:` directive now scans ahead
  of image-echo.** Found at T5's first spec review: the e2e tests never
  actually triggered a tool call, because `fake-llm`'s existing
  image-attachment echo short-circuited before any `CALL_TOOL:` scan.
  `reference/fake-llm` now checks an explicit `CALL_TOOL:<tool>:{...}`
  directive first, ahead of the image/tool-result checks, so a test
  message can carry both an attachment (for the image-echo positive
  control) and a directive that reliably calls the workspace tool.
- **The decoder's own count/total caps, and partial-write cleanup on
  failure, beyond what §4/§7 state.** `decode_frames` enforces
  `WORKSPACE_MAX_ATTACHMENTS`/`WORKSPACE_MAX_BYTES` a second time (T1
  spec review's suggestion, folded into T1 directly rather than deferred
  to T3) as defense in depth on top of the authoritative pre-Job check.
  `unpack_workspace` additionally removes any file it already wrote
  before a later attachment in the same stream fails decode — a failed
  run leaves the target directory exactly as it started, never a
  partially-populated `/workspace/attachments`, and never removes a path
  it did not itself create.
- **The cap-breach message includes the limits, matching §3's A7 text
  exactly:** `"attachments exceed the tool workspace limit (8 files)"` /
  `"attachments exceed the tool workspace limit (20971520 bytes)"` —
  confirmed as-shipped in `turn/workspace.rs`, not simplified to a
  bare refusal.

## Amendment (attachment handles, 2026-10-28)

A3 ("never earlier turns") now has a second route for earlier attachments: handles through the workload gateway (`GET /v1/attachments/:handle`, manifest flag `uses.attachments`). A12's fixed description sentence is unchanged. A13 ("earlier turn's attachments" out of scope) is delivered by `docs/specs/2026-10-28-v2-attachment-handles.md`. As before, the workspace frame is unchanged: it still holds only the current message's attachments.

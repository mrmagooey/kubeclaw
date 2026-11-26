# v2 command-template tools and the coordinator-owned executor

Status: approved r4 (auto-develop; r1 13 concerns, r2 4 concerns, r3 1 blocking item with its reviewer-stated fix and notes folded in). Cycle 1 of 4 of the flexible tools
programme (2: sandbox exec, 3: warm sandboxes, 4: managed PVC storage for tools).

## 1. Request

User, verbatim: "Design a system that would be more flexible and allow for arbitrary tool calls, whilst also keeping the
above restricted tool call functionality intact" → design accepted → "Use auto-develop to deliver first the new tool
system, then the pvc user storage". This cycle delivers the design's phase 1: the executor and command-template tools.
Constraints: today's wrapper tools (stdin JSON in, one JSON value out, `tool_manifest` rows without the new block) are
byte-for-byte unchanged; existing grants, broker credentials, egress profiles, approvals, background tools keep working;
YAGNI; existing patterns. The executor must be reusable by cycle 2 (model-written argv) and cycle 3 (invoked through
`pods/exec` in a long-lived pod, not as PID 1).

## 2. Today (facts)

- A tool is a `tool_manifest` row (name, digest-pinned image, args schema, credentials, resources, timeout, workspace,
  uses, run_as, scratch/shm, background). The schema `crates/proto/schemas/manifest-tool.schema.json` has
  `additionalProperties: false`; there is no command field.
- `K8sJobRunner` (`crates/coordinator/src/jobs/k8s.rs`) builds a Job whose container runs the image's own entrypoint,
  attaches to feed ONE JSON invocation on stdin, reads ONE JSON value from `pods/log` (8 MiB cap) and maps a non-zero exit
  to `tool exited <code>: <last 50 lines>`. stdout and stderr are interleaved in the log. `activeDeadlineSeconds` is the
  manifest `timeout_seconds`, or `background.deadline_seconds` (operator-capped) for a background tool.
- The workspace init container (only when the call has attachments) runs the coordinator's image
  (`workspace_init_image`) with `args: ["unpack-workspace", ...]` (the image ENTRYPOINT is the coordinator), fed by
  attach; init container statuses are looked up by name. The coordinator image is distroless static (musl), built with
  `cargo build -p kubeclaw-coordinator`. `/tmp` (scratch emptyDir, default 256 MiB) is mounted in every tool Job with
  `HOME=TMPDIR=/tmp`; the root filesystem is read-only.
- Approvals bind to `arguments_sha256` of the canonical arguments (`turn/approval.rs`); a parked run re-checks at resume.
- Highest migration 0080, highest PROJECT-STATE risk 343.

## 3. Decision log

| # | Question | Options | Chosen | Why | Conf. |
|---|---|---|---|---|---|
| E1 | How the executor reaches the pod | (a) a tiny static crate `kubeclaw-exec` shipped in the coordinator image, copied in by an init container; (b) the coordinator binary copies itself; (c) images must contain it | (a). New crate `crates/exec` (binary `kubeclaw-exec`; std, serde, serde_json, libc only), built musl static. `crates/coordinator/Dockerfile` and the e2e coordinator stage build `-p kubeclaw-coordinator -p kubeclaw-exec` and copy it to `/usr/local/bin/kubeclaw-exec`. Pod: emptyDir `kubeclaw-exec` (`sizeLimit: 16Mi`); init container `kubeclaw-exec-install`, FIRST in `initContainers`, image `workspace_init_image`, explicit `command: ["/usr/local/bin/kubeclaw-exec"]`, `args: ["install", "/.kubeclaw/exec"]` (copies `/proc/self/exe`, mode 0555), same hardened security context and fixed requests = limits as the workspace init (QoS unchanged); tool container mounts it read-only at `/.kubeclaw`, `command: ["/.kubeclaw/exec"]`, `args: []`. Init containers are always found by name (as `feed_workspace` already does); new tests index by name. An install failure (e.g. an install image without `kubeclaw-exec`) surfaces as `tool exited 1: the command-template executor could not be installed (<init container reason>)`. INSTALL: the coordinator image must cover every node architecture (a multi-arch manifest list in a mixed cluster). | Precedent; no wrapper; one static binary works in any image incl. `FROM scratch` | high |
| E2 | Where templates live | (a) optional `exec` block on `tool_manifest`; (b) a new manifest kind | (a): migration 0081 `tool_manifest.exec JSONB NULL`; schema gains optional `exec`. A row without it is a wrapper tool exactly as today. Same grants (`invoke tool:<name>`), credentials, egress-profile binding by `{name, image}`, `requires_approval`, run_as, scratch/shm, background. | No new permission: the operator writes the command line | high |
| E3 | The `exec` object (complete) | — | `{ "argv": [item, ...] (required, 1..=256 items), "stdin": string (optional), "cwd": string (optional), "timeout_seconds": int (optional), "output_max_bytes": int (optional, 1..=1048576, default 262144), "allow_dash": [slot] (optional), "paths": {slot: "workspace"} (optional) }`, `additionalProperties: false` at every level. `output: json` is NOT included (YAGNI). | One complete schema | high |
| E4 | Template grammar | (a) whole-element slots, `if` groups, array spread; (b) printf strings; (c) shell string | (a). `argv[0]` must be a literal absolute path. An item is a string or `{"if": "<slot>", "then": [strings]}` (no nesting). A string is a literal (`{{` `}}` escape braces), exactly `{slot}` (one element, never split), `{slot...}` (one element per array item), or `{workspace}` (the invocation workspace, only with `needs_workspace`). No partial interpolation (`--x={y}` refused; write `["--x", "{y}"]`). Slots are top-level `args_json_schema` properties typed string, integer, number, boolean (only as an `if` slot) or array of string/integer/number (only with `...`). A slot used outside an `if` must be `required`; a slot inside `then` must be the `if` slot itself or `required`. Presence: an `if` group is included when the slot is present and non-null and, for a boolean, `true`; an empty string counts as present; an empty array spreads to nothing and does NOT satisfy an `if`. Numbers render canonically: integers in decimal, other numbers by Rust's shortest round-trip `f64` form; a non-finite or exponent form is refused (`argument <slot> must be a plain number`). Registration refuses anything else with a field-specific 400. | Values never pass through a shell or get split; deterministic; checkable at registration | high |
| E5 | Option and stdin-marker injection | (a) refuse string values starting with `-`, and `-` alone, unless allowed; (b) rely on `--`; (c) nothing | (a): a string slot value or string array item that starts with `-` (including exactly `-`) is refused with `argument <slot> may not start with "-"` before any Job, unless the slot is in `allow_dash`. Number slots are exempt (a negative number is a value). NUL in any value is refused. | Safe default; numbers stay usable | medium |
| E6 | Path arguments | (a) a `paths` annotation confining a slot to the workspace; (b) document only | (a) minimal: `exec.paths: {"<slot>": "workspace"}` requires `needs_workspace`; such a value must be relative, contain no `..` segment, no NUL, and is rendered as `<workspace>/<value>`. Any other slot is unconfined; the guide and PROJECT-STATE state that confinement is only the image filesystem and the read-only root. Cycle 2 reuses the same check. | Cheap, and the common case (a user's file) becomes safe | medium |
| E7 | stdin, cwd, env | — | `stdin`: a literal or exactly `{slot}` (string slot); default empty. `cwd`: a literal absolute path; default the workspace when `needs_workspace`, else `/tmp` (always mounted). A missing cwd → `could not start <argv0>: cwd <path>: <error>`. No env templating; the child inherits the container env (image `ENV` and today's injected env, incl. the proxy/token variables and `HOME=TMPDIR=/tmp`), and can read the token file like any wrapper. | YAGNI; model-chosen env (LD_PRELOAD, PATH) is a hazard | high |
| E8 | Size bounds | — | Refused before any Job: an argv element > 131072 bytes; argv total > 1 MiB; stdin > 4 MiB; the encoded spec document (E9) > 6 MiB (JSON escaping can expand it), so attach delivery stays within its 30 s bound. | Below MAX_ARG_STRLEN and a typical ARG_MAX with env | high |
| E9 | What the coordinator sends | — | For an exec tool the stdin document is the executor spec `{"v":1,"argv":[...],"stdin":"...","cwd":"...","timeout_ms":n,"output_max_bytes":n}`. The executor refuses an unknown `v` with an `isError` result `the executor in the install image does not understand spec v<N> (coordinator and install image versions differ)`; later versions only add fields. Wrapper tools are fed exactly as today. | Handles version skew between the install image and the coordinator | high |
| E10 | Executor runtime behaviour | — | `execve` `argv[0]` directly (no shell, no PATH search), child in a new session/process group, stdin written then closed, stdout and stderr captured separately. Signals: SIGTERM, SIGINT and SIGHUP are handled and forwarded to the child group (SIGTERM, then SIGKILL after 2 s); a broken output pipe also kills the group. Reaping: if `getpid() == 1` reap every child (orphans included) until the direct child exits and its group is empty or killed; otherwise `waitpid` the direct child only. Timeout: SIGTERM the group at `timeout_ms`, SIGKILL 2 s later. The CLI keeps room for later subcommands (`install` today; cycle 3 adds a long-lived mode); the bare form runs one spec. Exit 0 with one result; exit non-zero only for a broken spec document. | Correct as PID 1 in a Job and as a non-PID-1 process under `pods/exec` | high |
| E11 | Result shape | — | One MCP JSON line: `{"content":[{"type":"text","text":T}],"isError":B,"_meta":{"kubeclaw/exec":{"exit_code":n\|null,"signal":s\|null,"timed_out":bool,"stdout_truncated":bool,"duration_ms":n}}}`. Success: T = stdout. Failure (non-zero exit, signal, timeout): T = `exit <n>` / `killed by signal <s>` / `timed out after <s> s`, then the stdout, then `--- stderr (last lines) ---` and up to 16 KiB of stderr tail. A spawn failure: `could not start <argv0>: <error>`. stdout is UTF-8-decoded lossily (one note line if replacement happened). Truncation keeps the head and the last 16 KiB with a marker. The encoded line is measured: if it exceeds 4 MiB the head is shrunk until it fits (control characters and replacement chars can expand). The coordinator reads `_meta` for its log line (E13); the model sees the text. Only the executor writes `_meta`: the child's output is only ever placed in `content` text, so a child cannot set `kubeclaw/user_message`, `kubeclaw/consumed` or any other `_meta` key; a `kubeclaw/exec` key in a wrapper tool's result is removed by the coordinator. The executor keeps a private duplicate of its own stdout for the result and gives the child pipes only, so a child cannot write into the log stream (it can at most fail its own call). | The model sees exit codes and stderr; never breaks the 8 MiB log read | high |
| E12 | Timeout defaults | — | The effective Job deadline D is `timeout_seconds`, or the effective background deadline. `exec.timeout_seconds` default = D − max(5, D/10) (minimum 1); an explicit value must be below D. `activeDeadlineSeconds` includes pull and init time, so partial output before the Job deadline is best effort (documented). | Fixes background tools; honest about pull time | high |
| E13 | Approval binding and audit | (a) a composite canonical string; (b) a separate digest suffix | (a). For an exec tool, rendering (E4-E8) is a pure function run on the FINAL arguments (after the `on_tool_call` rewrite and re-validation, after the schema check) and before the approval gate. The gate receives as its canonical string `{"args":<arguments>,"command":<rendered argv array>,"stdin_sha256":<hex or null>}`, built as a `serde_json::Value` and passed through `approval::canonical_args` (so bidi and invisible characters are escaped exactly as for arguments today). For this string the workspace is rendered SYMBOLICALLY as the literal prefix `<workspace>` (for `{workspace}` and `paths` slots), so the digest is stable across turns (a resumed background run has a new turn id and therefore a new `/workspace/<turn_id>`); only the spec fed to the executor carries the real path. `approval_gate` takes the canonical string instead of the argument `Value` (its four unit-test call sites and the turn call site change; wrapper tools pass `canonical_args(arguments)` as today), and `arguments_sha256` is unchanged code over that string. So the documented contract holds (`arguments_json` is the exact bytes digested), and every surface (text prompt, parked notice, `/v1/approvals` `arguments`, structured frames, kc-approval-ui) shows the command. `approval_max_args_bytes` applies to the whole string (roughly arguments plus command; an over-ceiling exec call is refused like any other; the guide tells operators to raise the ceiling for gated exec tools). docs/ADMIN-API.md documents the exec shape of `arguments` (an object with `args`, `command`, `stdin_sha256`); kc-approval-ui renders `arguments` as generic JSON text, so it needs no change. `ParkedCall.canonical_args`, `PreApproval` and the resume re-check are unchanged: a parked run re-renders at resume, and a changed template produces a different digest and is refused as today. A statically gated tool's `ApprovalKey` is per tool and unaffected. A wrapper tool's canonical string is unchanged. A tool's non-zero exit is a successful Job with `isError: true` (unlike a wrapper's `tool exited N`); the coordinator logs `exec tool` with tool, argv[0], argv length, exit_code, signal, timed_out, duration (never values). Audit rows and metrics are unchanged; documented. | The approver sees what runs; edits cannot ride an old approval | medium |
| E14 | Unchanged paths | — | Background exec tools work (the executor is the process; `background.reporting` is the binary's business). Parallel safety, quotas, capability tools unaffected. The k8s Job JSON for a wrapper tool is byte-identical (existing golden tests). | Restricted system intact | high |
| E15 | Admin surface | — | `PUT /admin/tools/:name` validates `exec` with field-specific 400s; GET returns it; `kubeclaw-admin registry put tool` passes it through. | Existing route | high |

## 4. Design

- **crates/exec** (new): `kubeclaw-exec install <dest>`; bare form: read the spec, run, print. Pure modules for spec
  parsing and output shaping (unit tests); process handling over libc.
- **Store**: migration 0081 (`exec JSONB NULL`); `ToolManifest` / `ToolManifestRow.exec`; `TOOL_COLUMNS`.
- **Proto schema**: optional `exec` (E3).
- **Coordinator**: `crates/coordinator/src/jobs/exec_template.rs` (new): `validate(exec, args_schema, needs_workspace)`
  (registration) and `render(exec, arguments, workspace) -> Result<ExecSpec, ToolError>` (call time; E4-E8). The turn
  renders before the approval gate (E13). `k8s.rs`: when `tool.exec` is set, add the install init container, volume,
  mount, command override and feed the spec; otherwise unchanged. `FakeJobRunner` records the fed document. Install image
  = `workspace_init_image`.
- **Images**: coordinator Dockerfile and `e2e/images.Dockerfile` build and ship `kubeclaw-exec`; a new e2e fixture
  `tool-exec-fixture` built `FROM scratch` with one static binary (`echo-args`, a tiny crate in `reference/`, printing its
  argv and stdin as JSON and exiting with a requested code, optionally spawning an orphan and sleeping); no shell, no
  `/proc` assumptions in the image.
- **Docs**: tool author guide "Command-template tools (no wrapper)"; INSTALL (image contents, multi-arch note, the field);
  PROJECT-STATE risks from 344 (dash default and `allow_dash`; unconfined non-path slots; an allowed interpreter
  `python3 -c {code}` is arbitrary code by the operator's choice; inherited env incl. token file; exec failures are
  successful Jobs; partial output best effort; architecture); CHANGELOG.

## 5. Testing

- **Unit**: grammar acceptance/refusal table (E3-E6); rendering (whole slot, spread, `if` boolean/absent/empty, numbers,
  `{workspace}`, paths, escapes); E5/E8 refusals; executor output shaping (truncation, lossy UTF-8, control-character
  expansion near the 4 MiB line bound, `v` mismatch).
- **Integration**: executor over real processes (exit codes, stdin, stderr tail, timeout and group kill, SIGTERM
  forwarding, non-PID-1 wait; PID-1 reaping via `unshare --pid --fork` when available, else skipped with a note);
  store round trip; coordinator turn with `FakeJobRunner` (rendered spec fed; refusals never reach the runner; a wrapper
  tool's document unchanged; the composite canonical string reaches the gate; a parked exec call resumed under a new turn id keeps the same digest; a changed template refuses a parked approval; a bidi character in a command element is escaped; install then workspace init containers both found by name);
  admin 400s; k8s Job JSON golden for an exec tool, unchanged golden for a wrapper.
- **e2e**: register `echo_args` (template with a required string slot, an `if` flag and a spread array) on the
  `FROM scratch` fixture; a channel turn whose fake model calls it gets the rendered argv and stdin back; a non-zero exit
  returns `isError` with stderr; a leading-dash value is refused without a Job; an orphan-spawning call completes (PID-1
  reaping); docs pins.

## 6. Round notes

Review history (3 coherence rounds, then approval at r4):

- Round 1 (r1 to r2, coherent: false, 13 concerns): the design was reshaped around a coordinator-owned static executor delivered by an
  init container (E1) rather than a wrapper per tool; the grammar was closed (whole-element slots, no partial interpolation, E4);
  option injection and stdin-marker handling became the dash rule (E5); path confinement became the minimal `paths` annotation
  (E6); size bounds (E8), the spec versioning (E9), signal and reaping behaviour as PID 1 and not (E10) and the result shape (E11)
  were written down.
- Round 2 (r2 to r3, coherent: false, 4 concerns): the approval binding was made a composite canonical string with a symbolic
  `<workspace>` so a resumed run keeps its digest (E13); the default `exec.timeout_seconds` was derived from the Job deadline,
  and background tools covered (E12); the result's `_meta` was made writable only by the executor (E11); the install-failure text and
  the multi-architecture note were added (E1).
- Round 3 (r3 to r4, coherent: true): one blocking item, with its reviewer-stated fix, and notes folded in; approved as r4.

Implementation notes (Task 4 and the cycle's earlier tasks):

- Executor (`crates/exec`): `timeout_ms` and `output_max_bytes` are REQUIRED in the spec document (the coordinator always sends them;
  the executor has no defaults of its own to drift). It calls `prctl(PR_SET_DUMPABLE, 0)` at startup so a same-uid child cannot open
  `/proc/<executor>/fd/*` and reach the private result descriptor (a child's own `execve` resets its own flag). When it is not PID 1 it
  sets `PR_SET_CHILD_SUBREAPER` so escaped descendants are adopted and cleaned up. After the direct child exits it drains the output
  pipes for at most 2 s (an orphan that still holds them does not hold the call). Stdout is capped at 1 MiB in memory before shaping
  (`output_max_bytes` shapes what the model sees). A same-uid child can still SIGSTOP the executor (PROJECT-STATE risk 350).
- Templates (`jobs/exec_template.rs`): `workspace` is a reserved slot name (a property of that name is refused at registration);
  numbers whose canonical form needs an exponent are refused (`argument <slot> must be a plain number`); an integer slot accepts a
  whole float such as `3.0` and renders it in decimal.
- e2e fixture: `reference/echo-args` (std and `serde_json` only) built static musl, shipped `FROM scratch` as
  `tool-exec-fixture:e2e`; its `--exit N`, `--orphan` and hidden `--sleep` conventions drive the exit-code and PID-1 reaping cases in
  `e2e/tests/exec_templates.rs`. The "no Job" case compares the Jobs and pods labelled `kubeclaw.io/tool=echo_args` before and after.

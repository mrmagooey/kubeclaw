# v2 operator egress profiles: direct egress for operator-bound tool images

Date 2026-10-26. Branch `feat/egress-profiles` off v2. This is item 4 of 5 in the tool-pod programme. It follows item 2 (`docs/specs/2026-10-25-v2-https-proxy.md`) and item 3 (`docs/specs/2026-10-26-v2-tcp-entries.md`).

Amended by `docs/specs/2026-12-24-v2-task-target-scope.md` (P2, "KubeClaw never creates or edits NetworkPolicies"): with `KUBECLAW_TASK_NETWORK_POLICIES` on, the coordinator writes `kc-task-*` policies for scoped tasks, and a scoped task's profile pods carry the task-scope label instead of the profile label.

## 1. Problem

Every tool Job today reaches only broker:8443 and restricted-dns:53. This is set by the static `kubeclaw-workload-egress` policy, and the Job posture is hardcoded in `jobs/k8s.rs build_job_spec_with`. Items 2 and 3 carry HTTPS and TCP through the broker, but nothing carries the following:
- UDP (SNMP, a tool's own DNS lookups);
- ICMP;
- raw sockets (nmap SYN, OS and UDP scans);
- normal DNS resolution of names outside the catalog.

So the user's scenario, "kick off a long-running nmap scan", cannot run.

## 2. Goals and non-goals

Goals:
- The infra operator can bind specific tool images to a named egress profile. A bound pod gains:
  - a label the operator's own NetworkPolicy selects;
  - optionally, cluster DNS;
  - optionally, unprivileged ICMP echo;
  - optionally, the NET_RAW capability;
  - optionally, forced per-call approval.
- Default off. An unbound tool's Job spec is byte-identical to today's.

Non-goals:
- Generating NetworkPolicies.
- A separate Job namespace.
- Any capability other than NET_RAW.
- uid/gid changes (delivered by item 5, docs/specs/2026-10-27-v2-tool-pod-small.md M1-M6).
- IPv6 (decided in item 5: not built, docs/specs/2026-10-27-v2-tool-pod-small.md M10).
- A progress channel for Job tasks.
- Any scanner logic.

## 3. Decisions

| # | Decision |
|---|---|
| P1 | **The invariant amended.** T3 egress is broker:8443 plus restricted DNS, *unless* the infra operator binds the tool's image to an egress profile. In that case the pod additionally gets whatever the operator's own NetworkPolicy for that profile allows. Amend arch spec §3.1 ("exactly one egress policy", "manifests cannot declare raw egress"; the manifest still cannot), §3.2 (workload DNS) and background-jobs D10. Also update the `e2e/tests/egress.rs` and `deploy/base/networkpolicy.yaml` comments. |
| P2 | **The operator writes the network rule.** KubeClaw never creates or edits NetworkPolicies, so the coordinator needs no NetworkPolicy RBAC. |
| P3 | **Operator file.** `KUBECLAW_EGRESS_PROFILES_PATH` (a ConfigMap-mounted JSON file) is validated by `crates/proto/schemas/egress-profiles.schema.json`. If unset there are no profiles. It is loaded at coordinator startup only, so a change needs a restart (amended 2027-01-01: reloaded on change, see "Amendment (2027-01-01, reload and several images)"). |
| P4 | **Binding.** `profiles[].tools` is a non-empty list of `{name, image}`. A profile applies to a tool call only when the registered manifest's `name` equals `tools[].name` AND its `image` string exactly equals `tools[].image`. There is no tool-manifest field, so neither tool authors nor `admin:tools` holders can request or move a binding. (Amended 2027-01-01, "declared profile requirement" below: a manifest may declare that the tool needs a binding; that still cannot request or move one.) |
| P5 | **Profile shape.** `{name: DNS-label (1..63), tools: [{name, image}], dns: "restricted"\|"cluster" (default restricted), capabilities: [] \| ["NET_RAW"] (default []), ping: bool (default false), requires_approval: bool (default false)}`, with `additionalProperties: false` throughout. |
| P6 | **Pod changes when bound.** These apply to both the foreground and the background runner path. The pod keeps `kubeclaw.io/workload=true`, `tier=t3` and `tool=<name>`, and adds:<br>• the label `kubeclaw.io/egress-profile=<profile>`;<br>• `dns: cluster` → `dnsPolicy: ClusterFirst` with no `dnsConfig`;<br>• `ping: true` → pod `securityContext.sysctls: [{name: net.ipv4.ping_group_range, value: "0 2147483647"}]`. This is a namespaced, Kubernetes-safe sysctl, and the range covers gid 65532;<br>• `NET_RAW` → the tool container's `capabilities: {drop: [ALL], add: [NET_RAW]}` and `allowPrivilegeEscalation: true`. The bounding set is then only NET_RAW. The image must `setcap cap_net_raw+eip` its binary, which a nosuid rootfs defeats. `allowPrivilegeEscalation` stays false unless NET_RAW is listed.<br>The workspace init container never changes. runAsNonRoot, the uid, seccomp RuntimeDefault and readOnlyRootFilesystem never change. |
| P7 | **Fail closed at load.** The coordinator refuses to start when any of the following holds:<br>• the file is unreadable or invalid JSON;<br>• it fails schema validation;<br>• a profile name is duplicated;<br>• a tool name appears in two profiles;<br>• the same `{name, image}` pair is listed twice. |
| P8 | **Digest hygiene.** At startup, a WARN is logged for each binding whose image does not contain `@sha256:`. The text says a mutable tag can be repointed. |
| P9 | **Resolution order.** The profile is resolved at the start of the tool-call path, before the approval check and before a background task is queued. If `tools[].name` matches but the image differs, the call fails closed immediately with `tool '<name>' is bound to egress profile '<profile>' but its registered image differs from the operator's binding`, and a WARN line is logged. There is no approval prompt, no task and no Job. When the image matches, approval is required if `manifest.requires_approval || profile.requires_approval`. |
| P10 | **Registration warning.** `PUT /admin/registry/tools/:name` for a name that a profile binds, but with a different image, is stored as submitted. The response carries a warning (the registration-warning pattern used for the scratch ceiling) naming the profile and the bound image. |
| P11 | **Visibility.** At startup the coordinator logs each profile's name, tools (name and image), dns, capabilities, ping and requires_approval. Every profiled Job spawn logs `egress_profile=<p> tool=<t> image=<i> job=<j>`. Running Jobs keep the posture they were spawned with: a binding change takes effect for new calls after the restart, and in-flight Jobs run to their deadline. |
| P12 | **Long-running scans** use the existing background Jobs, whose deadline is up to the operator cap. There is no progress channel, so the user sees nothing until completion. The result is the task's completion follow-up, capped by the existing 8 MiB log cap, with `tool output too large` above that. A deadline expiry yields no partial result. Docs advise tool authors to emit a compact summary (for example parsed nmap XML) and to chunk scans to fit the deadline. |
| P13 | **Documented risks.** These are listed in INSTALL and PROJECT-STATE:<br>• Traffic bypasses the broker, so there is no per-connection audit (correlate with CNI flow logs).<br>• `dns: cluster` reopens DNS tunnelling and lets the pod enumerate cluster Services by name.<br>• An operator `ipBlock` that covers pod, service, node or metadata ranges bypasses the broker and reaches other workloads. The INSTALL example uses `except` for these.<br>• NET_RAW needs `allowPrivilegeEscalation: true` on those pods.<br>• A namespace enforcing PSA `restricted` rejects NET_RAW or privilege escalation, `baseline` does not allow adding NET_RAW either, so a NET_RAW profile needs the namespace at PSA `privileged` (or a PSA exemption), which loosens the control plane too; ping and `dns: cluster` work under `baseline` and `restricted`.<br>• Some nmap modes need capabilities beyond NET_RAW; these modes are unsupported.<br>• Tag bindings are only as strong as the registry's tag immutability. |

## 4. Design

### 4.1 Coordinator
- `config.rs`: `EgressProfiles` is loaded from `KUBECLAW_EGRESS_PROFILES_PATH` and validated per P7. The startup log follows P8 and P11.
- `jobs/mod.rs` / `jobs/k8s.rs`: `EgressProfiles::resolve(name, image) -> Resolution { None, Bound(&Profile), ImageMismatch(&Profile) }`. `build_job_spec_with` takes `Option<&Profile>` and applies P6. `None` gives a spec byte-identical to the current one, which a test pins.
- The tool-call path (`turn/tools.rs` / `turn/approval.rs` and the background enqueue): resolve first (P9), then OR the approval requirement, then spawn.
- `admin` registry PUT: the P10 warning.

### 4.2 Deploy
- `deploy/base` is unchanged. The variable is unset, so the feature is off.
- e2e manifests:
  - a profiles ConfigMap with `e2e-direct`, bound to the `tool-http-get:e2e` image as registered under a dedicated tool name;
  - a mismatch profile;
  - an operator NetworkPolicy allowing direct TCP from pods labelled `e2e-direct` to the host fixture;
  - the coordinator env and mount.

## 5. Errors

| Case | Result |
|---|---|
| file invalid, duplicate name, tool in two profiles, duplicate pair | coordinator fails to start with a message naming the problem |
| name bound, image differs | tool call fails before approval, queueing and spawn; WARN line logged |
| unbound tool | unchanged |
| PUT of a bound name with a different image | stored, with a warning in the response |

## 6. Testing

- **Unit:**
  - Load and validation table: bad name, empty tools, unknown capability, bad dns, duplicates, tool in two profiles. A non-digest image produces a WARN.
  - `resolve` table.
  - Job spec per profile:
    - label;
    - ClusterFirst with no dnsConfig;
    - sysctl;
    - NET_RAW add plus `allowPrivilegeEscalation: true`;
    - `allowPrivilegeEscalation` false for unprofiled, ping-only and dns-only pods;
    - the init container unchanged;
    - the unprofiled spec byte-identical.
  - Approval OR.
- **Integration (runner and tool-call path):**
  - A bound tool's captured Job has the posture on both runner paths.
  - An image mismatch fails the call without an approval prompt or a queued task.
  - The registration warning.
- **E2E:**
  1. A profiled `tool-http-get` reaches the host fixture directly, over plain TCP with no proxy, and resolves through cluster DNS. The Job carries the label and ClusterFirst.
  2. The same image under an unprofiled tool name is blocked (negative control).
  3. An image-mismatch tool call fails with the P9 message.
  4. A docs pin.
  - Runtime NET_RAW and ping are NOT exercised in e2e; unit tests pin their spec. A ping e2e step runs only if the CNI permits ICMP to the fixture.

## 7. Docs

- INSTALL: a new "Egress profiles" section covering:
  - the file format and loading;
  - the NetworkPolicy example (kube-dns plus `ipBlock` with `except`);
  - NET_RAW (setcap, nosuid, bounding set);
  - ping;
  - PSA;
  - the update procedure (edit the ConfigMap, restart the coordinator; mismatched calls fail until then);
  - P13 risks.
- tool-author-guide: "Tools that need raw network access", including the nmap walkthrough of P12 and a setcap Dockerfile line.
- Arch spec §3.1 and §3.2 plus background-jobs D10 amendments, with the comment updates.
- CHANGELOG `[0.1.0]`.
- PROJECT-STATE note "implemented on `feat/egress-profiles`" with the P13 risks.

## Amendment (2027-01-01, reload and several images)

- **P3 (reload).** The file is still validated at startup (an invalid file still aborts startup), then reloaded: every replica reads it every 10 s and, only when its SHA-256 differs from the last content seen, parses it with the same rules. A valid new content that differs from the loaded profiles is installed for every later decision; an unreadable or invalid file keeps the last valid version. The path is read at startup only. A ConfigMap mounted through `subPath` never updates, so it must be mounted as a directory. Replicas are not coordinated: each applies a change after its own kubelet refresh plus up to 10 s.
- **P4 and P5 (several images).** A binding is `{name, image}` or `{name, images}` with 1 to 8 unique image strings (exactly one of the two keys), so the old and the new image of a rollout overlap. A call binds when its registered image is any listed image, and every listed image gets the profile's posture. The cross-profile rules are unchanged: a tool name is bound in one binding of one profile.
- **P7 (startup only).** The P7 refusals apply at startup. At reload they keep the last valid version instead, with a WARN per distinct bad content, `kubeclaw_egress_profile_reloads_total{result}` and the gauge `kubeclaw_egress_profile_file_rejected`.
- **P9 (admission and spawn).** The gate a call was admitted under (including a content-derived posture of its profile) travels with the call; the runner refuses the call before anything is created when its own resolution at spawn differs, so a call admitted without approval never runs under a profile that now requires approval. A warm `network: profile` pod's fingerprint carries the posture, so the first claim after a posture change replaces the pod.
- **P11 (reload log lines).** A reload logs `egress profiles reloaded` (path, the first 12 hex characters of the SHA-256, the number of profiles) followed by the startup lines, plus one INFO line per binding that lists more than one image. Running Jobs keep the posture they were spawned with; a change takes effect for new calls after the reload instead of after a restart.

## Amendment (2027-01-01, declared profile requirement)

- **P4 (a declared requirement).** A tool manifest may carry `"network": "profile"` (the only value; the sandbox manifest's word for "needs an operator binding under its key; refused without one"). It declares a requirement only: it never says what the pod may reach and cannot request or move a binding. Absent, a tool behaves exactly as before. Stored in the nullable column `tool_manifest.network` (migration `0135_tool_network.sql`); a stored value other than `profile` (a hand edit past the CHECK) reads as `profile`, with a WARN.
- **P9 (refusal).** A declaring tool that no binding names reads the gate `Missing` (so does an unbound `network: profile` sandbox, whose texts are unchanged). Its calls are refused at admission, before any approval prompt, task or Job, with the model-visible `tool '<name>' has network: profile but no egress profile binds it; the operator must bind it before the tool can run` (`tool_unavailable`) and one WARN; the runner refuses the same text at spawn for any path that reaches it. The refusal precedes the target-scope refusal: there is no profile pod to confine. Agent runs, `POST /v1/tool-calls` and `GET /v1/tools` do not offer such a tool, as for an image mismatch; in live turns it stays offered so the model gets the reason. A parallel call of it is a barrier.
- **P10 (registration).** `PUT /admin/registry/tools/<name>` with the field and no binding for the name stores the manifest and returns the warning `network is profile but no egress profile binds tool '<name>'; calls will be refused until one does`. GET returns the field only when it is set.
- **P11 (log lines).** At startup and after every applied reload, one WARN per declaring tool (and per `network: profile` sandbox) that no binding names. No metric.

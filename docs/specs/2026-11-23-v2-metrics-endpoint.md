# v2 coordinator metrics endpoint

Status: approved r3 (auto-develop; coherent at round 2, r2 notes applied). Closes PROJECT-STATE risk 295 ("The subagent metrics have no HTTP
endpoint") and the `OUTPUT_LIMIT_TRUNCATIONS` follow-up (PROJECT-STATE ~2430).

## 1. Request

User, verbatim: "Deliver all items in the suggested order"; item 4: "Coordinator metrics endpoint". Programme constraints:
the security model (T0 coordinator; least privilege; NetworkPolicy-confined listeners), existing patterns, YAGNI.

## 2. Today (facts)

- No metrics library (Cargo.lock has none). Two hand-rolled, process-global counter families:
  `turn/agent/run_metrics.rs` (`kubeclaw_agent_runs_total{profile,mode,status}`, `kubeclaw_agent_run_seconds` summary
  `_sum`/`_count`, `kubeclaw_agent_tokens_total{direction}`, with `render()` producing Prometheus text, called only by
  tests) and `OUTPUT_LIMIT_TRUNCATIONS` (`turn/mod.rs` ~2647, unlabelled, reserved name
  `kubeclaw_turn_output_truncated_total`, no renderer).
- Coordinator listeners: gRPC 9000 (channels), blob 9001 (channels; probes), admin 9002 (authenticated admin API),
  gateway 9003 (workloads via the broker). NetworkPolicy: `coordinator-gateway-ingress` selects `app: coordinator` with
  `policyTypes: [Ingress]`, so coordinator ingress is default-deny except the named peers (channels → 9000/9001, admin
  clients → 9002, broker → 9003); policies are additive, so a new port is closed until an allow rule names it. Existing
  cross-namespace rule precedent: `kubeclaw.io/capability-namespace` uses namespaceSelector AND podSelector. Nothing
  provisions a scraper. e2e has `netpol_probe.rs`; only Cilium enforces policy on this host (the e2e clusters). No deploy manifest mentions Prometheus.
- INSTALL "Operating subagents", "Metrics" says no endpoint serves the counters yet.

## 3. Decision log

| # | Question | Options | Chosen | Why | Conf. |
|---|---|---|---|---|---|
| M1 | Where is `/metrics` served? | (a) admin listener 9002 behind admin auth (`admin:metrics`); (b) a dedicated opt-in listener; (c) blob 9001 or gateway 9003 | (b): `KUBECLAW_METRICS_BIND` (unset or empty = no listener, the default; any `SocketAddr`, IPv4 or `[::]:port`). When set, the listener serves exactly `GET /metrics`, unauthenticated, plain HTTP; any other path 404; any other method on `/metrics` (including HEAD) 405. Security basis: coordinator ingress is default-deny (`coordinator-gateway-ingress`), so the port is unreachable until the M7 component adds an allow rule; a CNI that does not enforce NetworkPolicy defeats this exactly as it does for 9002/9003 (documented). Startup: bound INLINE when configured (`with_context("binding metrics listener")`, failure is fatal, as the gateway), then served in a spawned task with `shutdown.clone()` through `net::serve_with_header_timeout`. Not a readiness signal (probes stay on 9001); no `/healthz` here. | Standard Prometheus pull model; leaves the admin API's auth model untouched; 9001/9003 are reachable by T1/T2 pods; opt-in keeps today's installs unchanged | medium |
| M2 | What is exposed? | (a) the four existing families; (b) plus new instrumentation | (a): `kubeclaw_agent_runs_total`, `kubeclaw_agent_run_seconds` (`_sum`,`_count`), `kubeclaw_agent_tokens_total`, and `kubeclaw_turn_output_truncated_total` (the name already reserved in turn/mod.rs; counter, no labels), each with `# HELP` and `# TYPE`. Nothing else in this cycle. | Closes the named risks; new metrics are separate features (YAGNI) | high |
| M3 | Content and sensitivity | — | Counters only. Label values: `profile` is operator input constrained to the capability-name charset (≤ 20 profiles), plus fixed mode/status/direction words; no user, conversation, principal or content. Profile names do reveal operator naming to whoever may scrape, so the NetworkPolicy gate is mandatory, not optional. `run_metrics::render()` interpolates the label raw today: implement exposition-format escaping (`\`, `"`, newline) there, with a test. Content-Type `text/plain; version=0.0.4; charset=utf-8`; `Cache-Control: no-store`. | Content-free by construction; unauthenticated acceptable behind the policy | high |
| M4 | Registry | (a) add the `prometheus` / `metrics` crate; (b) a tiny in-house registry | (b): a new `crates/coordinator/src/metrics.rs` with `render_all() -> String` concatenating the families (each family keeps its own statics and renderer; `OUTPUT_LIMIT_TRUNCATIONS` gets a renderer next to it). No new dependency. | Four families do not justify a dependency | high |
| M5 | Replicas | — | Per-process counters; Prometheus scrapes each pod (pod-level target). Counters reset on restart (standard counter semantics). Documented. | Pull model handles it | high |
| M6 | Listener hardening | (a) add a concurrency cap; (b) header timeout only | (b): `net::serve_with_header_timeout` (header-read timeout, as the other axum listeners) and no request body is read; no concurrency cap (the response is a few KiB, rendered from in-memory counters; YAGNI). | DoS surface is trivial and the port is policy-confined | high |
| M7 | Deploy | (a) base manifests; (b) an optional kustomize component | (b): `deploy/components/metrics/`: a strategic-merge patch adding `KUBECLAW_METRICS_BIND=0.0.0.0:9004` and a `metrics` containerPort 9004 to the coordinator, and a SEPARATE NetworkPolicy object `coordinator-metrics-ingress` (not a patch of `coordinator-gateway-ingress`) allowing TCP 9004 from ONE `from` peer carrying both `namespaceSelector` (`kubeclaw.io/metrics-scraper: "true"`) and `podSelector` (`kubeclaw.io/metrics-scraper: "true"`) — never two peers (that would be an OR) — as the precedent at coordinator.yaml ~344-349. INSTALL states the cross-namespace trust boundary (whoever can label pods in a labelled namespace can scrape). Composition: added to the component list `install_render.rs` composes (~1539-1543, alongside dynamic-egress, secret-backend-kubernetes, service-policy, single-namespace, tunnel-egress) and to the doc pins; single-namespace patches `coordinator-egress` only, so it does not touch the new object — a render test with both composed asserts the metrics policy keeps its single peer with both selectors. No ServiceMonitor/PodMonitor (no CRD dependency); INSTALL shows a PodMonitor example. | Opt-in, least privilege at the network, follows component patterns | medium |
| M8 | TLS | (a) reuse listener TLS; (b) plain only | (b) plain HTTP; content-free counters inside a policy-confined port. Documented; TLS is a follow-up if asked. | YAGNI | medium |

## 4. Design

- `config.rs`: `metrics_bind: Option<SocketAddr>` from `KUBECLAW_METRICS_BIND` (empty/unset → None; invalid → startup error).
- `metrics.rs`: `render_all()`; `router()` with `/metrics` only; `turn/mod.rs` truncation counter renderer.
- `bin/kubeclaw-coordinator.rs`: spawn the listener when configured, with shutdown like the others.
- `deploy/components/metrics/` (kustomization, patch, networkpolicy).
- Docs: INSTALL (env table row pinned by docs_env_reference; a "Metrics" section replacing the subagents note at ~2855, which says three counters — now four; deploy component; scrape examples), PROJECT-STATE (risk 295 resolved; the truncation note updated), CHANGELOG.

## 5. Testing

- Unit: `render_all` contains all four families with HELP/TYPE; label escaping; config parsing (unset, empty, valid, invalid).
- Integration: start the router on an ephemeral port; `GET /metrics` 200 with the content type and no-store; after recording a run the counter increases; POST/HEAD → 405; unknown path (incl. `/healthz`) → 404; no body read.
- Bin: inline bind and fatal failure (source-order pin as for the gateway); listener not started when unset; mirror the gateway cases in `startup_modes.rs`, `graceful_shutdown.rs` (and `capability_ca_bundle_startup.rs` if it enumerates binds).
- Render: base alone has no rule naming 9004; the component adds `coordinator-metrics-ingress` with both selectors; composed with single-namespace it still renders (install_render).
- e2e (one test file, on shard 1, the Cilium cluster that enforces policy): the e2e coordinator manifest/overlay sets `KUBECLAW_METRICS_BIND=0.0.0.0:9004` and the `metrics` containerPort ONCE (no per-test rollout; harmless because the port stays closed without the policy). `metrics_endpoint_is_reachable_only_by_labelled_scrapers` creates and later deletes a second namespace labelled `kubeclaw.io/metrics-scraper`, applies `coordinator-metrics-ingress` (removed by a Drop guard), runs a subagent, then probes the coordinator POD IP on 9004 (no Service port is added) from pods using the `netpol_probe.rs` / `deploy/reference/netpol-probe.yaml` pattern (`curlimages/curl`, short `--max-time`, PASS/FAIL log lines): labelled pod in labelled namespace → 200 with the counter; unlabelled pod in the labelled namespace → fails; labelled pod in an unlabelled namespace → fails (proves the AND). No port-forward or kubelet check (they bypass policy).

## 6. Round notes

Round 2 (r2 → r3, coherent: true): e2e env set once in the e2e manifest (no per-test rollout); single-peer AND pinned by a render test; probe pattern, unlabelled-namespace negative, pod-IP target; named component list; startup/shutdown test mirrors.
Round 1 (r1 → r2): C1 default-deny ingress stated as the security basis; C2 namespace AND pod selector, trust boundary documented; C3 separate policy object, composition and render tests; C4 escaping implemented in `render()`; C5 no concurrency cap; C6 inline bind; C7 no `/healthz`, HEAD 405, IPv6 accepted; C8 in-cluster positive and negative probe on the Cilium shard following `netpol_probe.rs`; C9 env pins and the reserved name.

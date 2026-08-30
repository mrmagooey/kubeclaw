import { defineConfig } from 'vitest/config';

// Files that CANNOT run concurrently. Two independent reasons qualify a file,
// and both are load-bearing — see e2e/INFRA_LOG.md §9/§10.
//
//   (1) It mutates SHARED cluster infrastructure that other files depend on
//       (kubeclaw-redis-0, kubeclaw-channel-http, kubeclaw-credential-broker,
//       the orchestrator), or uses the shared `kubeclaw` namespace directly.
//       A parallel run measured 522 ioredis ECONNRESET and 101 test FILES
//       failing in setup while only 3 individual tests failed.
//
//   (2) It calls setupTestCluster(), i.e. it stands up a full Helm release.
//       Such files must never run in the UNBOUNDED parallel phase, where
//       ~93 files start at once and saturate the single minikube node.
//       Historically this was about the global cluster lock
//       (/tmp/kubeclaw-e2e-cluster.lock), which serialised every caller: two
//       93-file parallel runs each killed a different arbitrary subset with
//       "Hook timed out in 600000ms" (run 1: tool-job-oomkill; run 2:
//       gif-webp-attachment, tool-job-timeout). The lock is opt-in now
//       (KC_E2E_CLUSTER_LOCK=1), so the remaining constraint is node
//       capacity, not lock queueing — bounded concurrency satisfies it.
//
//   (3) It asserts on mutable state of the ONE shared mock-LLM server
//       (port 11434), whose tool-call queue is global. Any neighbour issuing
//       a chat completion dequeues an entry, so FIFO assertions fail with
//       "expected 'second_tool' to be 'first_tool'". Observed once in five
//       runs — rare, but it is a guaranteed race, not a flake.
//
// e2e/serial-phase-membership.test.ts enforces (2) automatically. (1) and (3)
// still need a human to notice; add the file and say which reason applies.
//
// So the suite runs in two phases (see the test:e2e script):
//   phase "parallel"  — everything else, in parallel, fast
//   phase "serial"    — these files only, one at a time
// Selected via KC_E2E_PHASE. Unset = run everything serially (always safe).
const DESTRUCTIVE = [
  'e2e/attachment-download.test.ts',
  'e2e/attachment-head.test.ts',
  'e2e/attachment-list.test.ts',
  'e2e/batch-slash-command.test.ts',
  'e2e/cancel-command.test.ts',
  'e2e/capabilities-slash-command.test.ts',
  'e2e/clear-slash-command.test.ts',
  'e2e/compact-summary.test.ts',
  'e2e/concurrent-sse.test.ts',
  'e2e/content-type-validation.test.ts',
  'e2e/credential-broker-authz.test.ts',
  'e2e/credential-broker-live-reload.test.ts',
  'e2e/credential-broker.test.ts',
  'e2e/credential-injection-istio.test.ts',
  'e2e/credential-injection.test.ts',
  'e2e/empty-message.test.ts',
  'e2e/export.test.ts',
  'e2e/filesystem-mcp-integration.test.ts',
  'e2e/gif-webp-attachment.test.ts',
  'e2e/group-queue-concurrency.test.ts',
  'e2e/group-secrets-ipc.test.ts',
  'e2e/healthz.test.ts',
  'e2e/helm-chart-template.test.ts',
  'e2e/helm-chart.test.ts',
  'e2e/helm-upgrade-preserves-data.test.ts',
  'e2e/help-slash-command.test.ts',
  'e2e/history-delete.test.ts',
  'e2e/history-pagination.test.ts',
  'e2e/image-attachment.test.ts',
  'e2e/inbound-message-persistence.test.ts',
  'e2e/message-id-ack.test.ts',
  'e2e/method-not-allowed.test.ts',
  'e2e/mock-llm-toolcall.test.ts',
  'e2e/mock-usage.test.ts',
  'e2e/orchestrator-metrics.test.ts',
  'e2e/orchestrator-restart-resilience.test.ts',
  'e2e/orchestrator.test.ts',
  'e2e/per-group-capabilities-e2e.test.ts',
  'e2e/per-group-capabilities-integration.test.ts',
  'e2e/per-group-capability-scale-down.test.ts',
  'e2e/per-group-capability-wake-from-zero.test.ts',
  'e2e/per-group-mcp-consumer-e2e.test.ts',
  'e2e/per-group-mcp-consumer-integration.test.ts',
  'e2e/phase-1-infrastructure.test.ts',
  'e2e/phase-2-integration.test.ts',
  'e2e/phase-3-end-to-end.test.ts',
  'e2e/phase-3-hook-capability.test.ts',
  'e2e/rate-limit-status.test.ts',
  'e2e/rate-limit.test.ts',
  'e2e/readyz.test.ts',
  'e2e/redis-acl-isolation.test.ts',
  'e2e/search-slash-command.test.ts',
  'e2e/secret-slash-command.test.ts',
  'e2e/sender-allowlist-drop.test.ts',
  'e2e/skills-slash-command.test.ts',
  'e2e/specialist-catalog.test.ts',
  'e2e/specialist-mention-routing.test.ts',
  'e2e/specialists-list.test.ts',
  'e2e/sse-keepalive.test.ts',
  'e2e/state-persistence.test.ts',
  'e2e/tool-job-oomkill.test.ts',
  'e2e/tool-job-prune.test.ts',
  'e2e/tool-job-result.test.ts',
  'e2e/tool-job-timeout.test.ts',
  'e2e/tool-job.test.ts',
  'e2e/tool-selection-provenance.test.ts',
  'e2e/tool-selection-sweep.test.ts',
  'e2e/unicode-roundtrip.test.ts',
];
/**
 * Files that are individually well-isolated — own namespace, own unique port —
 * but EXPENSIVE, because each does its own `helm install` + rollout wait. They
 * do not need to be alone; they need to not all start at once.
 *
 * Measured (see INFRA_LOG §13): moving these 15 into the unbounded parallel
 * phase took it from 83 files/110s/0 failures to 98 files/439s/6 failures, and
 * all six failures were these files timing out in `beforeAll`. The constraint
 * is NODE CAPACITY, not isolation. Running them at a bounded concurrency gets
 * most of the speedup without overwhelming the single minikube node.
 *
 * Invariant: BOUNDED must be a subset of DESTRUCTIVE, so the guard test's
 * rules still cover them, and no BOUNDED file may share a namespace with
 * another BOUNDED file. Both enforced by e2e/serial-phase-membership.test.ts.
 *
 * BOUNDED files MAY call setupTestCluster(). An earlier version of this
 * comment said they may not, because the global cluster lock was mandatory
 * and serialised every caller. The lock is now opt-in (KC_E2E_CLUSTER_LOCK=1),
 * so 8 BOUNDED files call it today and that is deliberate: measured over the
 * 10 callers, serial managed 3/10 files in 540s while 5 concurrent workers
 * finished all 10 in 456s. serial-phase-membership.test.ts enforces the
 * surviving rule — a lock-taker must be in BOUNDED or SERIAL_ONLY, never in
 * the unbounded parallel phase.
 */
const BOUNDED = [
  'e2e/attachment-download.test.ts',
  'e2e/attachment-head.test.ts',
  'e2e/attachment-list.test.ts',
  'e2e/batch-slash-command.test.ts',
  'e2e/cancel-command.test.ts',
  'e2e/capabilities-slash-command.test.ts',
  'e2e/clear-slash-command.test.ts',
  'e2e/compact-summary.test.ts',
  'e2e/concurrent-sse.test.ts',
  'e2e/content-type-validation.test.ts',
  'e2e/empty-message.test.ts',
  'e2e/export.test.ts',
  'e2e/gif-webp-attachment.test.ts',
  'e2e/group-queue-concurrency.test.ts',
  'e2e/group-secrets-ipc.test.ts',
  'e2e/healthz.test.ts',
  'e2e/helm-chart-template.test.ts',
  'e2e/helm-upgrade-preserves-data.test.ts',
  'e2e/help-slash-command.test.ts',
  'e2e/history-delete.test.ts',
  'e2e/history-pagination.test.ts',
  'e2e/image-attachment.test.ts',
  'e2e/inbound-message-persistence.test.ts',
  'e2e/message-id-ack.test.ts',
  'e2e/method-not-allowed.test.ts',
  'e2e/orchestrator-restart-resilience.test.ts',
  'e2e/per-group-capability-scale-down.test.ts',
  'e2e/per-group-capability-wake-from-zero.test.ts',
  'e2e/per-group-mcp-consumer-e2e.test.ts',
  'e2e/phase-1-infrastructure.test.ts',
  'e2e/phase-2-integration.test.ts',
  'e2e/phase-3-end-to-end.test.ts',
  'e2e/rate-limit-status.test.ts',
  'e2e/rate-limit.test.ts',
  'e2e/readyz.test.ts',
  'e2e/redis-acl-isolation.test.ts',
  'e2e/search-slash-command.test.ts',
  'e2e/secret-slash-command.test.ts',
  'e2e/sender-allowlist-drop.test.ts',
  'e2e/skills-slash-command.test.ts',
  'e2e/specialist-catalog.test.ts',
  'e2e/specialist-mention-routing.test.ts',
  'e2e/specialists-list.test.ts',
  'e2e/sse-keepalive.test.ts',
  'e2e/state-persistence.test.ts',
  'e2e/tool-job-oomkill.test.ts',
  'e2e/tool-job-prune.test.ts',
  'e2e/tool-job-result.test.ts',
  'e2e/tool-job-timeout.test.ts',
  'e2e/tool-job.test.ts',
  'e2e/tool-selection-sweep.test.ts',
  'e2e/unicode-roundtrip.test.ts',
];

/** DESTRUCTIVE minus BOUNDED — the files that genuinely must run alone. */
const SERIAL_ONLY = DESTRUCTIVE.filter((f) => !BOUNDED.includes(f));

const PHASE = process.env.KC_E2E_PHASE;
const PARALLEL_PHASE = PHASE === 'parallel';
const BOUNDED_PHASE = PHASE === 'bounded';
/**
 * Concurrency for the bounded phase.
 *
 * Measured at 4 on a single 12-core minikube node: 283 passed / 13 failed in
 * 1564s, and the failure SET reshuffled between runs rather than shrinking --
 * files that pass alone (image-attachment, redis-acl-isolation,
 * search-slash-command all verified 5/5 solo) failed under load, and
 * readyz AC5 "removed from Endpoints" passed while its twin "re-joins
 * Endpoints" failed. A failure set that moves between runs at the same commit
 * is resource contention, not defects.
 *
 * Each of these 52 files stands up a full Helm release (~8 PVCs), so 4 at once
 * is roughly 4 concurrent installs on one node. 2 trades wall time for a
 * result you can trust. Raise it only with a measured comparison, not a guess.
 */
/**
 * MEASURED 2026-08-29 on a swept single-node minikube. Do not change on
 * intuition; these are whole bounded-phase runs.
 *
 * BEFORE the deterministic bugs were fixed:
 *   4 workers                     -> 13 failures, 283 passed, 1564s
 *   1 worker, fileParallelism off ->  9 failures, 282 passed, 3906s
 *   1 worker + mock-LLM reset     ->  8 failures, 287 passed, 4104s
 * Removing concurrency entirely eliminated only ~4 of 13 at 2.5x the wall
 * time, and the two 1-worker runs disagreed about WHICH files failed. So at
 * that point concurrency was NOT the dominant cause, and 4 was the right
 * trade.
 *
 * AFTER ~16 deterministic bugs were fixed, the remaining population changed
 * character -- what is left is load-induced (port-forwards exceeding a 90s
 * budget, rollout restarts losing rows, 90s test timeouts):
 *   4 workers -> 9 failures, 287 passed, 296 executed, 1649s
 *   2 workers -> 5 failures, 291 passed, 296 executed, 2531s
 * Identical executed (296) and skipped (66) counts, so that is a real 44%
 * failure reduction, not tests quietly ceasing to run. Port-forward "not
 * ready" errors fell 7 -> 5 and every UND_ERR_SOCKET stayed at 0.
 *
 * 2 costs +53% wall time and is worth it while the suite is still being
 * stabilised. Revisit 4 once the remaining load-sensitive files
 * (compact-summary, readyz AC5) no longer depend on a pod restart or a 30s
 * endpoint-propagation window.
 */
const BOUNDED_WORKERS = Number(process.env.KC_E2E_BOUNDED_WORKERS ?? 2);

import { SkipReporter } from './e2e/lib/skip-reporter.js';

export default defineConfig({
  test: {
    name: 'e2e',
    globals: true,
    environment: 'node',
    include: BOUNDED_PHASE
      ? BOUNDED
      : PHASE === 'serial'
        ? SERIAL_ONLY
        : ['e2e/**/*.test.ts', 'e2e/**/*.spec.ts'],
    exclude: [
      'node_modules',
      'dist',
      'e2e/ci',
      'e2e/results',
      'e2e/.pre-merge-backup/**',
      'e2e/minikube-live*.test.ts',
      ...(PARALLEL_PHASE ? DESTRUCTIVE : []),
      // live-llm.test.ts owns its own setup (no minikube/helm) and probes
      // LIVE_LLM_BASE_URL (default localhost:11434, the Ollama default) at
      // module load. e2e/setup.ts's global mock LLM server also binds
      // localhost:11434 for every other e2e file, and that port is shared
      // across concurrent agents/processes on this host — so whenever any
      // e2e run (this file's own or a sibling file's, in this worktree or
      // another agent's) has that mock server up, the probe sees it as a
      // reachable "provider" and the suite runs its assertions against
      // canned mock replies instead of skipping. It has its own dedicated
      // config (vitest.live-llm.config.ts / npm run test:live-llm) which
      // does not start the mock server — run it only there.
      'e2e/live-llm.test.ts',
    ],
    testTimeout: 120000, // 2 minutes for e2e tests
    hookTimeout: 120000,
    teardownTimeout: 30000,
    reporters: ['verbose', 'json', new SkipReporter()],
    outputFile: {
      json: 'e2e/results/test-results.json',
    },
    coverage: {
      provider: 'v8',
      reporter: ['text', 'json', 'html'],
      reportsDirectory: 'e2e/results/coverage',
      exclude: ['node_modules/', 'e2e/', '**/.*.test.ts', '**/*.d.ts'],
    },
    env: {
      KUBECLAW_NAMESPACE: process.env.NAMESPACE || 'kubeclaw',
      // channel-runner.ts has a top-level `process.exit(1)` if this env
      // var is unset. Any test importing channel-runner (directly or
      // transitively) crashes without it. The value is only consumed
      // inside function bodies, so a placeholder is harmless.
      KUBECLAW_CHANNEL: process.env.KUBECLAW_CHANNEL || 'mock',
      // Per-test-cluster tests deploy a real Helm release inside minikube
      // but cannot route traffic from in-cluster pods to the host-side mock
      // LLM server.  Tests that require a real LLM (tool dispatch, OOMKill
      // reaction) guard themselves with KUBECLAW_NO_LLM and are skipped here.
      // Override with KUBECLAW_NO_LLM=false to run them against a live provider.
      KUBECLAW_NO_LLM: process.env.KUBECLAW_NO_LLM ?? 'true',
    },
    setupFiles: ['./e2e/setup.ts'],
    globalSetup: './e2e/global-setup.ts',
    sequence: {
      hooks: 'list',
    },
    pool: 'forks',
    // singleFork alone only limits execution to one OS process — vitest
    // still interleaves multiple test files' async beforeAll/test bodies
    // within that one fork unless fileParallelism is also disabled. That
    // interleaving is enough to race shared in-process singletons (e.g.
    // the mock LLM server's response queue in e2e/lib/mock-llm-server.ts)
    // even though only one fork is ever running.
    // Serial, single-fork ALWAYS — not just under CI. Measured: two full runs
    // at the same commit gave 6 failures and 17 failures with almost disjoint
    // failure sets, because parallel files race the shared mock LLM server
    // (one OS port, per-file module state), the shared kubectl port-forward,
    // and the shared cluster — state-persistence.test.ts deliberately deletes
    // the Redis pod out from under whatever else is running. A suite whose
    // result depends on scheduling order cannot be used to judge a change.
    // Serial is slower; a reproducible result is worth more than the minutes.
    // Override with KC_E2E_PARALLEL=1 only to deliberately hunt races.
    // KC_E2E_BOUNDED_WORKERS=1 means TRUE serial. maxWorkers:1 alone still lets
    // vitest interleave multiple files' async beforeAll/test bodies inside the
    // single fork (see the singleFork note above), which is enough to race
    // shared state -- so a "1 worker" run would not actually be a
    // zero-concurrency control. Disabling fileParallelism as well is what makes
    // it one.
    fileParallelism:
      PARALLEL_PHASE ||
      (BOUNDED_PHASE && BOUNDED_WORKERS > 1) ||
      process.env.KC_E2E_PARALLEL === '1',
    // Bounded phase only: cap concurrent workers so N helm installs run at a
    // time instead of all of them. Elsewhere this is left to vitest --
    // `fileParallelism: false` already forces maxWorkers to 1, which is what
    // the old `poolOptions.forks.singleFork` was expressing. That block was
    // DEAD CONFIG: `test.poolOptions` was removed in Vitest 4 (it printed a
    // deprecation on every run) and was being ignored outright.
    ...(BOUNDED_PHASE ? { maxWorkers: BOUNDED_WORKERS } : {}),
    bail: 0,
    // Auto-retry transient failures. The e2e suite shares an in-process
    // mock LLM server + a host-side kubectl port-forward + an external
    // minikube docker daemon; concurrent test files contend for ports
    // and IO and produce sporadic `fetch failed`, `ECONNRESET`, and
    // pod-not-ready blips that pass on the next try. This retry masks the
    // symptom rather than fixing it.
    //
    // This suite still doesn't run in CI, so the "let a CI run identify
    // flaky tests" plan this TODO used to describe was never actionable —
    // nobody has collected the pass/fail-on-retry data needed to annotate
    // specific tests with test.retry(n) and drop this back to 0. The e2e
    // consolidation pass (see e2e/lib/README.md) reduced *duplication* in
    // the port-forward/wait/helm-install code paths that produce this
    // contention, which may reduce flakiness, but nothing here has measured
    // that — do not lower this value without first running the suite
    // enough times to compare failure rates.
    retry: process.env.CI === 'true' ? 1 : 0,
  },
});

import { defineConfig } from 'vitest/config';
import path from 'path';

export default defineConfig({
  resolve: {
    // Force playwright-core to resolve from the project root so that vi.mock
    // interceptions applied by tests (which run in the root context) work for
    // code imported from container/agent-runner/src/ (which would otherwise
    // resolve to its own local node_modules copy).
    alias: {
      'playwright-core': path.resolve('./node_modules/playwright-core'),
    },
  },
  test: {
    // Default forks pool is uncapped (≈ core count). Each fork carries libuv's
    // threadpool + V8 background threads (~8-12 kernel tasks), and on Linux
    // threads count against the cgroup pids limit (2048 in our sandbox/CI,
    // shared with everything else in the session). Isolation also churns a
    // fresh fork per file across ~770 files, so spawn rate spikes the task
    // count. Cap concurrency to keep the footprint well under the limit.
    // ponytail: maxForks=2 trades some speed for headroom; drop to
    // singleFork:true if a runner's pids.max is tighter still.
    pool: 'forks',
    poolOptions: { forks: { maxForks: 2, minForks: 1 } },
    include: [
      'src/**/*.test.ts',
      'setup/**/*.test.ts',
      'container/agent-runner/**/*.test.ts',
      'container/workflow-engine/**/*.test.ts',
      // Static guards that analyse the e2e suite as TEXT. They need no cluster
      // and run in milliseconds, so they belong in the fast suite rather than
      // only inside a ~77-minute e2e run -- the whole point is to catch a bad
      // port claim before it costs someone a full run to discover.
      'e2e/port-allocation.test.ts',
      'e2e/label-selectors.test.ts',
      'e2e/phase-coverage.test.ts',
      'e2e/collection-time-gates.test.ts',
      'e2e/import-resolution.test.ts',
      'e2e/syntax.test.ts',
      'e2e/config.test.ts',
      'e2e/serial-phase-membership.test.ts',
      'e2e/setup-timeout.test.ts',
    ],
    // live-llm.test.ts fires an outbound LLM probe at module load. It is a
    // live integration test (skips when no provider is reachable) and does
    // not belong in the default unit suite. Run it via `npm run test:live`.
    exclude: [
      '**/node_modules/**',
      '**/.git/**',
      'container/workflow-engine/src/live-llm.test.ts',
    ],
    globals: true,
  },
});

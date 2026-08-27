import { defineConfig } from 'vitest/config';
import { SkipReporter } from './e2e/lib/skip-reporter.js';
import { existsSync, readFileSync } from 'fs';
import { resolve } from 'path';

// Extend the base e2e config settings.
const e2eDir = resolve(import.meta.dirname, '..');

export default defineConfig({
  test: {
    name: 'e2e-phase1',
    globals: true,
    environment: 'node',
    include: ['e2e/phase-1*.test.ts'],
    testTimeout: 120000,
    hookTimeout: 120000,
    teardownTimeout: 30000,
    reporters: ['verbose', new SkipReporter()],
    env: {
      KUBECLAW_NAMESPACE: process.env.NAMESPACE || 'kubeclaw',
      KUBECLAW_CHANNEL: process.env.KUBECLAW_CHANNEL || 'mock',
      KUBECLAW_NO_LLM: process.env.KUBECLAW_NO_LLM ?? 'true',
    },
    setupFiles: ['./e2e/setup.ts'],
    globalSetup: './e2e/global-setup.ts',
    sequence: { hooks: 'list' },
    pool: 'forks',
    fileParallelism: process.env.CI !== 'true',
    poolOptions: {
      forks: { singleFork: process.env.CI === 'true' },
    },
    retry: process.env.CI === 'true' ? 1 : 0,
  },
});
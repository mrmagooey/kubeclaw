import { defineConfig } from 'vitest/config';
import { fileURLToPath } from 'node:url';
import { dirname, resolve } from 'node:path';

const here = dirname(fileURLToPath(import.meta.url));

export default defineConfig({
  test: {
    // Vitest resolves `include` globs relative to process.cwd() (the repo
    // root when invoked via `npm run test:workflow-engine`), not the config
    // file's directory. Pin `root` here so `src/**/*.test.ts` resolves
    // against this sub-project regardless of the caller's cwd.
    root: here,
    include: ['src/**/*.test.ts'],
    // live-llm.test.ts fires an outbound LLM probe at module load and skips
    // when no provider is reachable. It is a live integration test; keep it
    // out of the default sub-project run (invoke it explicitly when a
    // provider is available).
    exclude: ['src/live-llm.test.ts', '**/node_modules/**', '**/dist/**'],
    pool: 'forks',
  },
});

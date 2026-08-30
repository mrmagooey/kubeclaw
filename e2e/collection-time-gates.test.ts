/**
 * Static guard: no e2e file may gate its suite on a value that is only true
 * after `beforeAll` has run.
 *
 * vitest COLLECTS every file before it runs any `beforeAll`. So a module-scope
 * `const up = redisAvailable()` — where `redisAvailable()` reports a
 * connection made in setup.ts's `beforeAll` — is always false, and
 * `describe.skipIf(!up)` skips the suite unconditionally, forever, whatever
 * Redis is actually doing.
 *
 * This is not hypothetical: message-queue.test.ts and tool-catalog-spawn.test.ts
 * did exactly this, and their 16 tests could never run in ANY run. It cancels
 * out of every before/after comparison because it is equally wrong on both
 * sides, which is precisely why it survived so long. Use redisConfigured()
 * (backed by an env var global-setup sets before collection) instead.
 */
import { describe, it, expect } from 'vitest';
import { readdirSync, readFileSync } from 'node:fs';

/** Functions whose value is only meaningful after setup.ts's beforeAll. */
const RUNTIME_ONLY = ['redisAvailable', 'getSharedRedis', 'getMockLlmPort'];

describe('collection-time gates', () => {
  const files = readdirSync('e2e')
    .filter((f) => f.endsWith('.test.ts'))
    .map((f) => `e2e/${f}`);

  it('finds e2e test files to analyse', () => {
    expect(files.length).toBeGreaterThan(50);
  });

  it('no file calls a runtime-only helper at module scope', () => {
    const offenders: string[] = [];
    for (const file of files) {
      const src = readFileSync(file, 'utf8');
      src.split('\n').forEach((line, i) => {
        // Module scope only: a top-level declaration starts at column 0.
        // Calls nested inside a function/callback are indented and are fine.
        if (!/^(const|let|var)\s/.test(line)) return;
        for (const fn of RUNTIME_ONLY) {
          if (new RegExp(`=\\s*${fn}\\s*\\(`).test(line)) {
            offenders.push(`${file}:${i + 1} — ${fn}() at module scope`);
          }
        }
      });
    }
    expect(
      offenders,
      `These run at COLLECTION time, before setup.ts's beforeAll, so they are ` +
        `always falsy and any suite gated on them can never run:\n${offenders.join('\n')}`,
    ).toEqual([]);
  });
});

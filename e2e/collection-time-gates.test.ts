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

  it('no file calls a runtime-only helper before beforeAll runs', () => {
    const offenders: string[] = [];
    // A `describe` BODY also runs at collection time, so an indented
    // `const redis = getSharedRedis()!` inside describe() is just as broken as
    // one at column 0 -- message-queue.test.ts had exactly that, with a comment
    // asserting the opposite. Walk back to the nearest enclosing callback: if
    // it is describe(), the call happens during collection.
    const OPENER = /\b(describe|beforeAll|beforeEach|afterAll|afterEach|it|test)\b\s*[.(]/;
    for (const file of files) {
      const src = readFileSync(file, 'utf8');
      const lines = src.split('\n');
      lines.forEach((line, i) => {
        const declares = /^\s*(const|let|var)\s/.test(line);
        if (!declares) return;
        for (const fn of RUNTIME_ONLY) {
          if (!new RegExp(`=\\s*${fn}\\s*\\(`).test(line)) continue;
          let enclosing = 'module scope';
          for (let j = i - 1; j >= 0; j--) {
            const m = OPENER.exec(lines[j]);
            if (m) { enclosing = m[1]; break; }
          }
          if (enclosing === 'module scope' || enclosing === 'describe') {
            offenders.push(
              `${file}:${i + 1} — ${fn}() in ${enclosing}, which runs at collection time`,
            );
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

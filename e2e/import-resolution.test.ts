/**
 * Static guard: every relative import in the e2e suite must resolve to a file
 * that exists.
 *
 * Needs no cluster and runs in milliseconds.
 *
 * Why: bcfce77 (2026-06-20) deleted src/channels/irc.ts in the runtime-adapter
 * cutover and removed its unit test, but missed e2e/orchestrator.test.ts, which
 * still did `await import('../src/channels/irc.js')`. Those 2 tests failed with
 * "Cannot find module" in EVERY run for two months. A dynamic import inside a
 * test body fails at run time, not at type-check time, so tsc never caught it
 * and the failure looked like just another flaky e2e test.
 */
import { describe, it, expect } from 'vitest';
import { readdirSync, existsSync, readFileSync } from 'node:fs';
import { dirname, resolve } from 'node:path';

/** Matches `from './x.js'`, `import('./x.js')` and `import type('./x.js')`. */
const IMPORT_RE = /(?:from|import)\s*\(?\s*['"](\.[^'"]+)['"]\s*\)?/g;

describe('e2e import resolution', () => {
  const files = readdirSync('e2e')
    .filter((f) => f.endsWith('.ts'))
    .map((f) => `e2e/${f}`);

  it('finds e2e files to analyse', () => {
    expect(files.length).toBeGreaterThan(50);
  });

  it('every relative import resolves to an existing file', () => {
    const broken: string[] = [];
    for (const file of files) {
      // Strip comments first. Without this the guard matches the import
      // specifiers quoted in its OWN doc comment and reports itself -- the
      // vacuous-guard failure mode that has bitten three guards in this repo.
      const src = readFileSync(file, 'utf8')
        .replace(/\/\*[\s\S]*?\*\//g, '')
        .replace(/^\s*\/\/.*$/gm, '');
      const dir = dirname(file);
      for (const m of src.matchAll(IMPORT_RE)) {
        const spec = m[1];
        // TS emits .js specifiers for .ts sources; try both, plus directory
        // index and extensionless forms.
        const base = resolve(dir, spec);
        const candidates = [
          base,
          base.replace(/\.js$/, '.ts'),
          base.replace(/\.js$/, '.tsx'),
          `${base}.ts`,
          `${base}.js`,
          `${base}/index.ts`,
          `${base}/index.js`,
        ];
        if (!candidates.some((c) => existsSync(c))) {
          const line = src.slice(0, m.index).split('\n').length;
          broken.push(`${file}:${line} — '${spec}' resolves to nothing`);
        }
      }
    }
    expect(
      broken,
      `Imports pointing at files that do not exist:\n${broken.join('\n')}`,
    ).toEqual([]);
  });
});

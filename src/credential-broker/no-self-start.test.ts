/**
 * Regression guard for the credential-broker double-start.
 *
 * src/credential-broker/index.ts is NOT a bundle root -- esbuild inlines it
 * into dist/index.js (scripts/bundle-entrypoints.mjs). A module-identity
 * direct-run guard (`import.meta.url === process.argv[1]`) therefore evaluates
 * TRUE inside the orchestrator bundle, so startBroker() ran once from the guard
 * and once from the KUBECLAW_MODE dispatch in src/index.ts. The second call hit
 * `EADDRINUSE :::8080`, the pod crash-looped, and all five credential-* e2e
 * files burned a 120s rollout timeout in beforeAll -- ~35 minutes per run.
 *
 * startBroker() must have exactly one caller: the dispatch in src/index.ts.
 */
import { describe, it, expect } from 'vitest';
import { readFileSync } from 'fs';
import { join } from 'path';

const BROKER = join(process.cwd(), 'src/credential-broker/index.ts');

/** Strip line and block comments so prose about the bug never matches. */
function stripComments(src: string): string {
  return src.replace(/\/\*[\s\S]*?\*\//g, '').replace(/^\s*\/\/.*$/gm, '');
}

describe('credential-broker has no self-start guard', () => {
  it('does not reference process.argv[1] or import.meta.url', () => {
    const code = stripComments(readFileSync(BROKER, 'utf8'));
    const offenders = [
      ...(/process\.argv\[1\]/.test(code) ? ['process.argv[1]'] : []),
      ...(/import\.meta\.url/.test(code) ? ['import.meta.url'] : []),
    ];
    expect(
      offenders,
      `src/credential-broker/index.ts must not detect whether it is the ` +
        `process entrypoint. It is inlined into dist/index.js, so any such ` +
        `check is TRUE inside the orchestrator bundle and starts the broker ` +
        `a second time (EADDRINUSE on the authz port, CrashLoopBackOff).`,
    ).toEqual([]);
  });

  it('never invokes startBroker() at module top level', () => {
    const code = stripComments(readFileSync(BROKER, 'utf8'));
    // Any `startBroker(` that is not the declaration is an invocation --
    // at any indentation, so an `if (...) { startBroker(); }` block is caught
    // too. That indented shape is exactly what the original bug looked like.
    const calls = [...code.matchAll(/(\w+\s+)?startBroker\s*\(/g)].filter(
      (m) => (m[1] ?? '').trim() !== 'function',
    );
    expect(
      calls.length > 0,
      `startBroker() is invoked at top level in src/credential-broker/index.ts. ` +
        `Its only caller must be the KUBECLAW_MODE dispatch in src/index.ts.`,
    ).toBe(false);
  });

  it('src/index.ts is still the one place that calls startBroker()', () => {
    const idx = readFileSync(join(process.cwd(), 'src/index.ts'), 'utf8');
    expect(
      /startBroker\s*\(\s*\)/.test(idx),
      'src/index.ts no longer calls startBroker(); the broker would never ' +
        'start in credential-broker mode.',
    ).toBe(true);
  });
});

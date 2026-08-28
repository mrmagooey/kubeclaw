/**
 * Guards the invariant that broke two consecutive parallel runs in different
 * ways (see e2e/INFRA_LOG.md §10).
 *
 * `setupTestCluster()` acquires a GLOBAL lock (/tmp/kubeclaw-e2e-cluster.lock),
 * so every file that calls it is serialised against every other caller. When
 * such a file runs in the parallel phase, its lock wait happens inside
 * vitest's `beforeAll` — and vitest's hook timeout does not know about the
 * lock, so an arbitrary subset of lock-takers dies with "Hook timed out"
 * depending purely on queue order. That is nondeterminism by construction.
 *
 * Therefore: any file calling setupTestCluster MUST be in the DESTRUCTIVE
 * (serial phase) list in vitest.e2e.config.ts.
 */
import { describe, it, expect } from 'vitest';
import { readFileSync, readdirSync } from 'fs';
import { join } from 'path';

const E2E_DIR = join(process.cwd(), 'e2e');
const CONFIG = join(process.cwd(), 'vitest.e2e.config.ts');

function listFromConfig(name: string): Set<string> {
  const src = readFileSync(CONFIG, 'utf8');
  const start = src.indexOf(`const ${name} = [`);
  const end = src.indexOf('];', start);
  if (start === -1 || end === -1) {
    throw new Error(`could not locate ${name} list in vitest.e2e.config.ts`);
  }
  return new Set(
    Array.from(src.slice(start, end).matchAll(/'(e2e\/[^']+)'/g)).map(
      (m) => m[1],
    ),
  );
}

function serialPhaseFiles(): Set<string> {
  return listFromConfig('DESTRUCTIVE');
}

function lockTakingFiles(): string[] {
  return (
    readdirSync(E2E_DIR)
      .filter((f) => f.endsWith('.test.ts'))
      // Exclude this file — it names the symbol in prose and would self-match.
      .filter((f) => f !== 'serial-phase-membership.test.ts')
      .filter((f) =>
        /\bsetupTestCluster\s*\(/.test(readFileSync(join(E2E_DIR, f), 'utf8')),
      )
      .map((f) => `e2e/${f}`)
  );
}

describe('serial phase membership', () => {
  it('every setupTestCluster caller is in the serial phase', () => {
    const serial = serialPhaseFiles();
    const missing = lockTakingFiles().filter((f) => !serial.has(f));
    expect(
      missing,
      `These files call setupTestCluster() (global lock) but are not in the ` +
        `DESTRUCTIVE list in vitest.e2e.config.ts, so they would run in the ` +
        `parallel phase and time out nondeterministically. Add them:\n` +
        missing.map((f) => `  '${f}',`).join('\n'),
    ).toEqual([]);
  });

  it('the serial phase list only names files that exist', () => {
    const present = new Set(
      readdirSync(E2E_DIR)
        .filter((f) => f.endsWith('.test.ts'))
        .map((f) => `e2e/${f}`),
    );
    const stale = [...serialPhaseFiles()].filter((f) => !present.has(f));
    expect(stale, `stale entries in DESTRUCTIVE: ${stale.join(', ')}`).toEqual(
      [],
    );
  });

  it('BOUNDED is a subset of DESTRUCTIVE', () => {
    const serial = serialPhaseFiles();
    const stray = [...listFromConfig('BOUNDED')].filter((f) => !serial.has(f));
    expect(
      stray,
      `BOUNDED entries missing from DESTRUCTIVE: ${stray.join(', ')}. ` +
        `SERIAL_ONLY is derived as DESTRUCTIVE minus BOUNDED, so a BOUNDED ` +
        `file that is not in DESTRUCTIVE would run in NO phase at all and ` +
        `silently stop being tested.`,
    ).toEqual([]);
  });

  it('no BOUNDED file takes the global cluster lock', () => {
    const bounded = listFromConfig('BOUNDED');
    const offenders = lockTakingFiles().filter((f) => bounded.has(f));
    expect(
      offenders,
      `These files call setupTestCluster() and are in BOUNDED: ` +
        `${offenders.join(', ')}. Lock-takers serialise on the global lock no ` +
        `matter how many workers run, and the queue wait happens inside ` +
        `vitest's beforeAll — so they would time out nondeterministically ` +
        `exactly as they did in the parallel phase. Move them to SERIAL_ONLY.`,
    ).toEqual([]);
  });

  it('no two BOUNDED files share a Kubernetes namespace', () => {
    // BOUNDED files run concurrently, so two of them installing into the same
    // namespace race each other's helm release. Five files share
    // 'kubeclaw-test-pgc' — they are deliberately NOT all in BOUNDED for this
    // reason. Own-namespace is the property that makes a file safe here.
    const nsRe = /'(kubeclaw-(?:e2e|test)-[a-z0-9-]+)'/g;
    const byNs = new Map<string, string[]>();
    for (const rel of listFromConfig('BOUNDED')) {
      const src = readFileSync(join(process.cwd(), rel), 'utf8');
      for (const ns of new Set(
        Array.from(src.matchAll(nsRe)).map((m) => m[1]),
      )) {
        byNs.set(ns, [...(byNs.get(ns) ?? []), rel]);
      }
    }
    const clashes = [...byNs.entries()].filter(([, files]) => files.length > 1);
    expect(
      clashes.map(([ns, files]) => `${ns}: ${files.join(', ')}`),
      'These BOUNDED files share a namespace and would race each other. ' +
        'Move all but one to SERIAL_ONLY, or give them separate namespaces.',
    ).toEqual([]);
  });
});

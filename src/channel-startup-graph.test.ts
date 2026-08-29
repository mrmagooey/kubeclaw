/**
 * Architecture fitness test: the channel must not statically import the
 * Kubernetes client.
 *
 * Two independent reasons:
 *
 * 1. **Cost.** `@kubernetes/client-node` takes ~19s to parse and evaluate
 *    (measured inside the pod; CPU-bound, and no faster on a warm page cache).
 *    A static edge puts that on every channel pod's startup, which is on the
 *    critical path of every `helm install` the e2e suite performs.
 * 2. **Architecture.** Channel pods are low-privilege and have no Kubernetes
 *    API access by design (see CLAUDE.md). Holding the client is a smell even
 *    when it is never called.
 *
 * Five separate static paths existed when this was first measured, each hidden
 * behind a different chain (runtime/index, k8s/ipc-redis, a
 * per-group-capabilities barrel re-export, capabilities/reconciler, and
 * direct-llm-runner). Fixing them one at a time was whack-a-mole; this test
 * makes the invariant checkable instead.
 *
 * Dynamic `import()` is intentionally NOT counted — deferring the load is the
 * fix, so `await import('../k8s/job-runner.js')` inside a function is fine.
 *
 * Analysed over `src/**` (TypeScript), NOT `dist/`. dist/channel-runner.js is
 * now an esbuild bundle (scripts/bundle-entrypoints.mjs) whose only remaining
 * imports are externals, so a dist-based check would pass vacuously and this
 * guard would silently stop guarding anything.
 */
import { describe, it, expect } from 'vitest';
import { readFileSync, existsSync } from 'fs';
import { join, dirname, normalize } from 'path';

const SRC = join(process.cwd(), 'src');

function staticDeps(file: string): string[] {
  const src = readFileSync(file, 'utf8');
  const out: string[] = [];
  // `import ... from 'x'` / `export ... from 'x'` / bare `import 'x'`.
  // NOTE the [\s\S] rather than [^\n]: import statements in this codebase are
  // routinely multi-line —
  //     import {
  //       KubeConfig,
  //     } from '@kubernetes/client-node';
  // A single-line-only regex silently misses those, which made an earlier
  // version of this guard pass while the very edge it exists to catch was
  // present. Caught by a red/green check that refused to go red.
  for (const m of src.matchAll(
    /(?:^|\n)\s*(?:import|export)\b([\s\S]*?)from\s+'([^']+)'/g,
  )) {
    // `import type { X } from` is erased at compile time — not a runtime edge.
    if (/^\s*type\b/.test(m[1])) continue;
    out.push(m[2]);
  }
  for (const m of src.matchAll(/(?:^|\n)\s*import\s+'([^']+)'/g))
    out.push(m[1]);
  return out;
}

function pathToKubernetesClient(entry: string): string[] | null {
  const target = 'EXT:@kubernetes/client-node';
  const prev = new Map<string, string | null>([[entry, null]]);
  const queue = [entry];
  while (queue.length) {
    const cur = queue.shift()!;
    if (!existsSync(cur)) continue;
    for (const spec of staticDeps(cur)) {
      // Source imports are written with a .js suffix (NodeNext) but resolve to
      // .ts on disk.
      const next = spec.startsWith('.')
        ? normalize(join(dirname(cur), spec)).replace(/\.js$/, '.ts')
        : `EXT:${spec}`;
      if (prev.has(next)) continue;
      prev.set(next, cur);
      if (next === target) {
        const chain: string[] = [];
        let n: string | null | undefined = next;
        while (n) {
          chain.push(n.replace(SRC + '/', ''));
          n = prev.get(n);
        }
        return chain.reverse();
      }
      if (!next.startsWith('EXT:') && existsSync(next)) queue.push(next);
    }
  }
  return null;
}

describe('channel startup import graph', () => {
  it('channel-runner does not statically reach @kubernetes/client-node', () => {
    const entry = join(SRC, 'channel-runner.ts');
    if (!existsSync(entry)) throw new Error('src/channel-runner.ts missing');
    const chain = pathToKubernetesClient(entry);
    expect(
      chain,
      chain
        ? `Static import chain re-introduced (~19s on every channel pod ` +
            `start):\n  ${chain.join('\n    -> ')}\n` +
            `Fix: make the offending edge a dynamic import() at the call site, ` +
            `or import from the concrete module instead of a barrel that ` +
            `value-re-exports a k8s type.`
        : '',
    ).toBeNull();
  });
});

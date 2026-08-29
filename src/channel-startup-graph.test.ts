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
 */
import { describe, it, expect } from 'vitest';
import { readFileSync, existsSync } from 'fs';
import { join, dirname, normalize } from 'path';
import { globSync } from 'fs';

const DIST = join(process.cwd(), 'dist');

function staticDeps(file: string): string[] {
  const src = readFileSync(file, 'utf8');
  const out: string[] = [];
  // `import ... from 'x'` / `export ... from 'x'` / bare `import 'x'`.
  for (const m of src.matchAll(
    /(?:^|\n)\s*(?:import|export)[^;\n]*?from\s+'([^']+)'/g,
  ))
    out.push(m[1]);
  for (const m of src.matchAll(/(?:^|\n)\s*import\s+'([^']+)'/g)) out.push(m[1]);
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
      const next = spec.startsWith('.')
        ? normalize(join(dirname(cur), spec))
        : `EXT:${spec}`;
      if (prev.has(next)) continue;
      prev.set(next, cur);
      if (next === target) {
        const chain: string[] = [];
        let n: string | null | undefined = next;
        while (n) {
          chain.push(n.replace(DIST + '/', ''));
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
    const entry = join(DIST, 'channel-runner.js');
    if (!existsSync(entry)) {
      throw new Error('dist/channel-runner.js missing — run `npm run build`');
    }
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

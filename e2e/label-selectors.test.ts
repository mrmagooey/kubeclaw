/**
 * Guards e2e label selectors against labels that actually exist.
 *
 * e2e/rate-limit-status.test.ts waited on `-l kubeclaw.io/pod-type=channel`.
 * No such label exists anywhere in this repo. A selector matching no pods makes
 * `kubectl get -o jsonpath=...` return an empty string, which never equals
 * 'True', so the readiness loop ran its full 300s timeout and then threw. All 6
 * tests in that describe were skipped and the file reported as an unexplained
 * suite-level failure -- most of its 732s runtime.
 *
 * Labels come from TWO places and both count as defined:
 *   - helm/kubeclaw/templates/*.yaml -- chart-applied (role, component, ...)
 *   - src/** -- applied at runtime by the orchestrator (capability, scope,
 *     owner-group, group-hash, group-secrets, ...)
 * Checking only the chart flags 7 legitimate runtime labels as phantom.
 */
import { describe, it, expect } from 'vitest';
import { readFileSync, readdirSync } from 'fs';
import { join } from 'path';

const E2E_DIR = join(process.cwd(), 'e2e');
const TEMPLATE_DIR = join(process.cwd(), 'helm/kubeclaw/templates');
const SRC_DIR = join(process.cwd(), 'src');
const SELF = 'label-selectors.test.ts';

/** Recursively list files under `dir` ending in `ext`. */
function walk(dir: string, ext: string, out: string[] = []): string[] {
  for (const e of readdirSync(dir, { withFileTypes: true })) {
    const full = join(dir, e.name);
    if (e.isDirectory()) walk(full, ext, out);
    else if (e.name.endsWith(ext)) out.push(full);
  }
  return out;
}

/** Every `kubeclaw.io/<key>` the chart or src/ actually sets. */
function definedLabelKeys(): Set<string> {
  const keys = new Set<string>();
  for (const f of [...walk(TEMPLATE_DIR, '.yaml'), ...walk(SRC_DIR, '.ts')]) {
    const src = readFileSync(f, 'utf8');
    for (const m of src.matchAll(
      /kubeclaw\.io\/([A-Za-z0-9._-]+)\s*['"`]?\s*[:=]/g,
    )) {
      keys.add(m[1]);
    }
  }
  return keys;
}

/** Every `kubeclaw.io/<key>=` used as a selector in an e2e test file. */
function selectorUses(): Map<string, string[]> {
  const uses = new Map<string, string[]>();
  for (const f of readdirSync(E2E_DIR).filter(
    (n) => n.endsWith('.test.ts') && n !== SELF,
  )) {
    // Strip comments first: files legitimately DESCRIBE a bad selector in
    // prose (this guard's own header does), and matching that would report a
    // phantom that no longer exists in code.
    const src = readFileSync(join(E2E_DIR, f), 'utf8')
      .replace(/\/\*[\s\S]*?\*\//g, '')
      .replace(/^\s*\/\/.*$/gm, '');
    for (const m of src.matchAll(/kubeclaw\.io\/([A-Za-z0-9._-]+)\s*=/g)) {
      uses.set(m[1], [...(uses.get(m[1]) ?? []), f]);
    }
  }
  return uses;
}

describe('e2e label selectors match reality', () => {
  it('every kubeclaw.io/* selector names a label that actually exists', () => {
    const defined = definedLabelKeys();
    const bad: string[] = [];
    for (const [key, files] of selectorUses()) {
      if (!defined.has(key)) {
        bad.push(
          `kubeclaw.io/${key} (used by ${[...new Set(files)].join(', ')})`,
        );
      }
    }
    expect(
      bad,
      'These selectors name labels neither the chart nor src/ ever sets, so ' +
        'they match zero pods. kubectl then returns an empty string and ' +
        'readiness waits silently burn their full timeout before failing. ' +
        'Known labels: ' +
        [...defined].sort().join(', '),
    ).toEqual([]);
  });

  it('the extractors are not vacuous', () => {
    // A refactor that changes how labels are written would otherwise make the
    // check above pass by finding nothing to compare.
    const defined = definedLabelKeys();
    expect(defined.has('role'), 'expected kubeclaw.io/role to be found').toBe(
      true,
    );
    expect(
      defined.has('capability'),
      'expected runtime labels to be found',
    ).toBe(true);
    expect(selectorUses().size).toBeGreaterThan(3);
  });
});

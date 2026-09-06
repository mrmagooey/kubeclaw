/**
 * Guards the e2e fixed-port registry.
 *
 * Most e2e files bind a hardcoded localhost port and declare it in a header
 * comment. ~93 of them run concurrently in the parallel phase, so two files
 * claiming one port collide with EADDRINUSE -- but only sometimes, depending
 * purely on scheduling. That is indistinguishable from a flaky test.
 *
 * A real instance: audit.test.ts declared 14164 and then bound a second
 * channel on `HTTP_PORT + 1` (= 14165), which is history-edit.test.ts's
 * declared port. Two full-suite runs at the same commit disagreed about
 * whether audit.test.ts passed. Reading the port registry could not reveal
 * it, because 14165 was never declared anywhere -- it was computed.
 *
 * So this guard covers BOTH shapes: literal declarations and ports derived by
 * arithmetic from another constant.
 */
import { describe, it, expect } from 'vitest';
import { readFileSync, readdirSync } from 'fs';
import { join } from 'path';

const E2E_DIR = join(process.cwd(), 'e2e');
const SELF = 'port-allocation.test.ts';

/**
 * Only HOST ports can collide. Anything below this is a CONTAINER port living
 * inside a pod's own network namespace -- 4080 (channel httpPort), 6379
 * (Redis) and 5678 are each declared by many files and are all correct.
 * Every host port this suite binds is in the 14xxx/16xxx/18xxx/19xxx blocks.
 */
const HOST_PORT_FLOOR = 11000;

function testFiles(): string[] {
  return readdirSync(E2E_DIR)
    .filter((f) => f.endsWith('.test.ts') && f !== SELF)
    .sort();
}

/** `const ANY_NAME = 14164;` -- constant names may contain digits (E2E_PORT). */
function declaredPorts(src: string): number[] {
  return [
    ...src.matchAll(
      /^const\s+[A-Za-z0-9_]*PORT[A-Za-z0-9_]*\s*=\s*(\d{4,5})\s*;/gm,
    ),
  ].map((m) => Number(m[1]));
}

/** `HTTP_PORT + 1` -- a port derived from another constant in the same file. */
function derivedPorts(src: string): number[] {
  const out: number[] = [];
  for (const m of src.matchAll(
    /([A-Za-z0-9_]*PORT[A-Za-z0-9_]*)\s*\+\s*(\d+)/g,
  )) {
    const base = src.match(
      new RegExp(`^const\\s+${m[1]}\\s*=\\s*(\\d{4,5})\\s*;`, 'm'),
    );
    if (base) out.push(Number(base[1]) + Number(m[2]));
  }
  return out;
}

function portMap(): Map<number, string[]> {
  const byPort = new Map<number, string[]>();
  for (const f of testFiles()) {
    const src = readFileSync(join(E2E_DIR, f), 'utf8');
    const ports = [...declaredPorts(src), ...derivedPorts(src)].filter(
      (p) => p >= HOST_PORT_FLOOR,
    );
    for (const p of new Set(ports)) {
      byPort.set(p, [...(byPort.get(p) ?? []), f]);
    }
  }
  return byPort;
}

describe('e2e fixed-port allocation', () => {
  it('no port is claimed by two different files', () => {
    const clashes = [...portMap().entries()]
      .filter(([, files]) => files.length > 1)
      .map(([port, files]) => `${port}: ${files.join(', ')}`);
    expect(
      clashes,
      'These e2e files claim the same localhost port. Files in the parallel ' +
        'phase run concurrently, so this is an intermittent EADDRINUSE that ' +
        'looks exactly like flakiness. Give each its own port and declare it ' +
        'in the file header.',
    ).toEqual([]);
  });

  it('every host port is claimed by exactly one file', () => {
    // Sanity check that the extractor still sees the registry at all. If a
    // refactor renames the port constants, the collision test above would go
    // vacuously green -- this keeps that failure visible.
    //
    // Floor recalibrated 2026-09 (repo split): 81 host-behavior e2e files
    // moved to kubeclaw-channel-http, taking most of the port-declaring
    // files with them. Core now has 88 e2e/*.test.ts files and the
    // extractor finds 22 declared/derived host ports. 15 is comfortably
    // below that (tolerates further file churn) while still catching total
    // regex failure, which would drop map.size to 0.
    const map = portMap();
    expect(
      map.size,
      'No host ports were found in e2e/*.test.ts. The extraction regexes are ' +
        'probably stale, which would make the collision check vacuous.',
    ).toBeGreaterThan(15);
  });
});

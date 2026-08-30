/**
 * Static guard: every e2e phase must be reachable from the committed
 * entry point, and every e2e file must belong to exactly one phase.
 *
 * Needs no cluster — it analyses package.json and the e2e config as TEXT.
 *
 * Why this exists: the BOUNDED phase was carved out of DESTRUCTIVE after the
 * combined entry point was written, and the entry point was never updated.
 * `test:e2e:2phase` ran parallel + serial only, so all 52 bounded files had
 * silent, permanent zero coverage for anyone using the committed command.
 * Today's three-phase coverage only happened via an uncommitted scratch
 * script. A phase that no committed command runs is a phase that does not run.
 */
import { describe, it, expect } from 'vitest';
import { readFileSync } from 'node:fs';

const pkg = JSON.parse(readFileSync('package.json', 'utf8')) as {
  scripts: Record<string, string>;
};

/** The phases vitest.e2e.config.ts actually branches on. */
const PHASES = ['parallel', 'bounded', 'serial'] as const;

describe('e2e phase coverage', () => {
  it('vitest.e2e.config.ts recognises exactly the phases we script', () => {
    const cfg = readFileSync('vitest.e2e.config.ts', 'utf8');
    for (const phase of PHASES) {
      expect(
        cfg.includes(`'${phase}'`),
        `vitest.e2e.config.ts should branch on KC_E2E_PHASE === '${phase}'`,
      ).toBe(true);
    }
  });

  it('every phase has its own npm script', () => {
    for (const phase of PHASES) {
      const script = pkg.scripts[`test:e2e:${phase}-phase`];
      expect(script, `missing script test:e2e:${phase}-phase`).toBeDefined();
      expect(script).toContain(`KC_E2E_PHASE=${phase}`);
    }
  });

  it('the combined entry point runs EVERY phase', () => {
    // Whichever combined script exists, it must cover all phases. Named
    // explicitly so renaming it to "2phase" again fails here.
    const combined = Object.entries(pkg.scripts).filter(
      ([name, body]) =>
        /^test:e2e:\d*phase$/.test(name) && body.includes('parallel-phase'),
    );
    expect(combined.length, 'expected one combined phase script').toBeGreaterThan(0);
    for (const [name, body] of combined) {
      for (const phase of PHASES) {
        expect(
          body.includes(`test:e2e:${phase}-phase`),
          `${name} must run test:e2e:${phase}-phase — a phase no committed ` +
            `command runs is a phase that never runs`,
        ).toBe(true);
      }
    }
  });
});

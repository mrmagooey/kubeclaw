/**
 * Skip-visibility reporter for e2e runs.
 *
 * Most e2e tests are gated behind a cluster/tooling availability check
 * (`clusterAvailable`, `hasHelm`, `providerAvailable`, ...) and skip
 * *silently* when unavailable, so a misconfigured environment looks
 * identical to a real green run. This reporter, on `onTestRunEnd`:
 *
 *  1. Prints a per-file summary of how many tests skipped and why —
 *     using the dynamic `ctx.skip(note)` note when present, else the
 *     test name itself (many files already interpolate the runtime skip
 *     reason into the test/suite name — see e.g.
 *     e2e/group-queue-concurrency.test.ts's `skipReason` constant).
 *  2. Fails the run (non-zero exit) if the fraction of tests that
 *     actually executed (passed+failed, vs. total) falls below
 *     `E2E_MIN_EXECUTED_RATIO`. Defaults to 0 (disabled) so a local
 *     no-cluster run stays green; set it (e.g. `0.5`) in CI to catch a
 *     mass-skip masquerading as success.
 */
import type { Reporter } from 'vitest/reporters';
import type { TestCase, TestModule } from 'vitest/node';

const MIN_EXECUTED_RATIO = Number(process.env.E2E_MIN_EXECUTED_RATIO ?? 0);

function skipReason(test: TestCase): string {
  const result = test.result();
  if (result.state === 'skipped' && result.note) return result.note;
  return test.name;
}

export class SkipReporter implements Reporter {
  onTestRunEnd(testModules: readonly TestModule[]): void {
    let passed = 0;
    let failed = 0;
    let skipped = 0;
    let todo = 0;
    const lines: string[] = [];

    for (const mod of testModules) {
      const tests = [...mod.children.allTests()];
      // `it.todo` also reports state 'skipped', but it means "deliberately
      // unimplemented", not "environment gated". Counting todos in the ratio
      // would let a growing backlog of todo markers trip the floor for a
      // reason that has nothing to do with cluster health, so split them out.
      const skippedTests = tests.filter(
        (t) => t.result().state === 'skipped' && t.options.mode !== 'todo',
      );
      passed += tests.filter((t) => t.result().state === 'passed').length;
      failed += tests.filter((t) => t.result().state === 'failed').length;
      skipped += skippedTests.length;
      todo += tests.filter((t) => t.options.mode === 'todo').length;
      if (skippedTests.length === 0) continue;

      const file = mod.moduleId.replace(`${process.cwd()}/`, '');
      const reasons = [...new Set(skippedTests.map(skipReason))];
      lines.push(`  ${file}: ${skippedTests.length} skipped`);
      for (const reason of reasons.slice(0, 3)) {
        lines.push(`    - ${reason}`);
      }
      if (reasons.length > 3) {
        lines.push(`    ... and ${reasons.length - 3} more distinct reason(s)`);
      }
    }

    const total = passed + failed + skipped;
    const executed = passed + failed;
    console.log('\n=== e2e skip summary ===');
    console.log(lines.length ? lines.join('\n') : '  (no skipped tests)');
    console.log(
      `\nExecuted ${executed}/${total} tests (${passed} passed, ${failed} failed, ` +
        `${skipped} skipped)${todo ? `, plus ${todo} todo (excluded from the ratio)` : ''}.`,
    );

    if (MIN_EXECUTED_RATIO > 0 && total > 0) {
      const ratio = executed / total;
      if (ratio < MIN_EXECUTED_RATIO) {
        console.error(
          `\nFAIL: only ${executed}/${total} tests executed (${(ratio * 100).toFixed(1)}%), ` +
            `below the E2E_MIN_EXECUTED_RATIO=${MIN_EXECUTED_RATIO} floor. Likely cause: no ` +
            'Kubernetes cluster reachable, Helm not installed, or no LLM provider configured ' +
            '(the tests gate on clusterAvailable/hasHelm/providerAvailable checks). Set ' +
            'E2E_MIN_EXECUTED_RATIO=0 to disable this floor for local no-cluster runs.',
        );
        process.exitCode = 1;
      }
    }
  }
}

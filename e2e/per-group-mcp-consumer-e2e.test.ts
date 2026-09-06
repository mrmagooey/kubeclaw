import { describe, it, beforeAll, afterAll } from 'vitest';
import { execSync } from 'child_process';

// Own namespace — mirrors e2e/per-group-mcp-consumer-integration.test.ts's
// PGC_TEST_NAMESPACE idiom — so this file never touches the shared `kubeclaw`
// namespace/release used by e2e/global-setup.ts.
const NAMESPACE = process.env.PGC_E2E_TEST_NAMESPACE || 'kubeclaw-test-pgc-e2e';

function sh(cmd: string): string {
  return execSync(cmd, { encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] });
}

describe('per-group MCP consumer e2e', () => {
  beforeAll(async () => {
    try {
      sh(
        `kubectl create namespace ${NAMESPACE} --dry-run=client -o yaml | kubectl apply -f -`,
      );
    } catch (err) {
      console.warn('namespace setup failed:', err);
    }
    // Build + load the echo image so a future implementation of the roundtrip
    // test below can scrape it from this namespace.
    try {
      sh(`./conformance/fixtures/echo-mcp/build.sh kubeclaw-echo-mcp:test`);
      sh(`minikube image load kubeclaw-echo-mcp:test 2>&1 || true`);
    } catch (err) {
      console.warn('echo image setup failed:', err);
    }
  }, 300_000);

  afterAll(() => {
    // Best-effort cleanup of any per-group Deployments left over, then the
    // namespace itself — this file must not leak cluster state.
    try {
      sh(
        `kubectl delete deployment -l kubeclaw.io/capability=echo -n ${NAMESPACE} 2>&1 || true`,
      );
      sh(
        `kubectl delete service -l kubeclaw.io/capability=echo -n ${NAMESPACE} 2>&1 || true`,
      );
      sh(
        `kubectl delete networkpolicy -l kubeclaw.io/capability=echo -n ${NAMESPACE} 2>&1 || true`,
      );
      sh(
        `kubectl delete namespace ${NAMESPACE} --ignore-not-found --timeout=90s 2>&1 || true`,
      );
    } catch {
      // ignore
    }
  });

  // The integration test in e2e/per-group-mcp-consumer-integration.test.ts
  // covers: schema scrape + cached, endpoint resolves, MCP HTTP call works.
  //
  // The full LLM-driven path (orchestrator pushes mcp-group entry in
  // capabilities_update → channel runtime sees mcp__echo__echo in tool
  // list → LLM calls it → response reaches the user) requires a mock-LLM
  // + channel-pod orchestration harness that doesn't exist in e2e/ yet.
  // Phase B Spec 2 (filesystem) ships the first real consumer test of
  // that path; this file is a placeholder so the task ledger has an entry.
  it.todo(
    'per-group MCP consumer: full LLM roundtrip via orchestrator capability push',
  );
});

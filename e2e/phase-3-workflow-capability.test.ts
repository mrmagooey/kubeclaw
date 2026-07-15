/**
 * E2E: 'workflow' capability kind renders via the Helm chart.
 *
 * This is the outermost-interface test for the new `kind: 'workflow'`
 * capability. It does not require a built kubeclaw-workflow-engine image in
 * the cluster — it verifies that declaring a cluster-scoped workflow
 * capability in `Values.capabilities` renders a Deployment + Service carrying
 * the workflow image, port, and `kubeclaw/capability` label.
 *
 * The orchestrator-side buildWorkflowYaml() path (which emits the
 * `kubeclaw-component: capability-workflow` label) is covered by
 * src/capabilities/builders/workflow.test.ts. The registry/discovery wiring
 * is covered by src/capabilities/registry.test.ts and client.test.ts.
 *
 * NOTE: the static capability-pods template is kind-agnostic and defaults
 * the container port to 8080 when `port` is unset, but the workflow engine
 * container listens on 3000. Helm-deployed workflow capabilities must set
 * `port: 3000` explicitly (as the first test case below does).
 */
import { describe, it, expect, beforeAll } from 'vitest';
import { spawnSync } from 'child_process';
import { isKubernetesAvailable } from './setup.js';

const CHART_DIR = './helm/kubeclaw';
const hasHelm = spawnSync('helm', ['version'], { encoding: 'utf8' }).status === 0;

// Base render flags — keep secrets valid so the chart renders cleanly.
function render(extraArgs: string[] = []): string {
  const args = [
    'template',
    'wf-e2e',
    CHART_DIR,
    '--set',
    'secrets.anthropicApiKey=test',
    '--set',
    'redis.password=test',
    ...extraArgs,
  ];
  const result = spawnSync('helm', args, { encoding: 'utf8' });
  expect(result.status, result.stderr).toBe(0);
  return result.stdout;
}

describe.skipIf(!hasHelm)('workflow capability — helm template e2e', () => {
  beforeAll(() => {
    // The suite is helm-only; the cluster availability check just records
    // whether a live cluster is present (used by other phase-3 suites).
    void isKubernetesAvailable();
  });

  it('renders a Deployment + Service for a cluster-scoped workflow capability', () => {
    const out = render([
      '--set',
      'capabilities.dag-runner.kind=workflow',
      '--set',
      'capabilities.dag-runner.image=kubeclaw-workflow-engine:latest',
      '--set',
      'capabilities.dag-runner.port=3000',
    ]);

    // The static capability-pods template names resources kubeclaw-capability-<name>.
    expect(out).toContain('name: kubeclaw-capability-dag-runner');
    expect(out).toContain('app: kubeclaw-capability-dag-runner');
    expect(out).toContain('kubeclaw/capability: dag-runner');
    expect(out).toContain('image: kubeclaw-workflow-engine:latest');
    expect(out).toContain('containerPort: 3000');

    // A Service must accompany the Deployment, selecting the same app label.
    expect(out).toMatch(
      /kind: Service[\s\S]+?name: kubeclaw-capability-dag-runner[\s\S]+?app: kubeclaw-capability-dag-runner/,
    );
  });

  it('does not render a workflow capability when none is declared', () => {
    const out = render();
    expect(out).not.toContain('kubeclaw-capability-dag-runner');
  });
});

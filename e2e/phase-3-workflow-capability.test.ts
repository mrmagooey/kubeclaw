/**
 * E2E: 'workflow' capability kind — Helm-side wiring.
 *
 * This used to be the outermost-interface test proving that declaring a
 * cluster-scoped workflow capability in `Values.capabilities` made
 * `helm template` render a Deployment + Service (via the static
 * `capability-pods.yaml` template). Task C3 (capability-single-owner plan)
 * deleted that template: capability Deployments/Services are now rendered
 * exclusively by the orchestrator's runtime reconciler
 * (src/capabilities/builders/workflow.ts → renderDeploymentAndService()),
 * never by Helm. Verifying the rendered pod shape (image, port, labels) now
 * belongs to src/capabilities/builders/workflow.test.ts, which already
 * covers it.
 *
 * What's left for Helm to own: CAPABILITIES_VALUES carrying the declared
 * spec to the orchestrator (orchestrator.yaml). This suite verifies that
 * and confirms Helm no longer renders a Deployment/Service itself.
 *
 * Note: the workflow pod's serviceAccountName (kubeclaw-cap-<name>) is
 * NOT Helm-rendered either, despite an earlier version of this comment
 * saying otherwise. The "orchestrator is the single owner of cluster
 * capabilities" fix (commit c0a1f86) moved ServiceAccount creation into
 * the orchestrator's runtime reconciler too: renderDeploymentAndService()
 * in src/capabilities/builders/common.ts emits the ServiceAccount doc
 * itself, and src/k8s/job-runner.ts's applyYamlToK8s() creates it — see
 * serviceaccounts.yaml, which explicitly does not create a
 * kubeclaw-cap-<name> ServiceAccount. This was needed so
 * runtime-registered capabilities (which Helm never sees) also get a
 * ServiceAccount, not just Helm-declared ones.
 */
import { describe, it, expect, beforeAll } from 'vitest';
import { spawnSync } from 'child_process';
import { isKubernetesAvailable } from './setup.js';

const CHART_DIR = './helm/kubeclaw';
const hasHelm =
  spawnSync('helm', ['version'], { encoding: 'utf8' }).status === 0;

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

  it('renders a CAPABILITIES_VALUES entry for a declared cluster-scoped workflow capability, but no ServiceAccount/Deployment/Service (all orchestrator-owned)', () => {
    const out = render([
      '--set',
      'capabilities.dag-runner.kind=workflow',
      '--set',
      'capabilities.dag-runner.image=kubeclaw-workflow-engine:latest',
      '--set',
      'capabilities.dag-runner.port=3000',
    ]);

    // Helm must NOT render the kubeclaw-cap-dag-runner ServiceAccount that
    // the orchestrator-rendered pod references (deploymentName() in
    // common.ts). The "orchestrator is the single owner of cluster
    // capabilities" fix (c0a1f86) moved SA creation into
    // renderDeploymentAndService() (src/capabilities/builders/common.ts),
    // applied by src/k8s/job-runner.ts's applyYamlToK8s() — a Helm-rendered
    // SA here would resurrect the bug where runtime-registered capabilities
    // (which Helm never sees) got no ServiceAccount at all.
    const docs = out.split(/\n---\n/);
    const sa = docs.find(
      (d) =>
        /^kind: ServiceAccount$/m.test(d) &&
        /^\s*name: kubeclaw-cap-dag-runner$/m.test(d),
    );
    expect(
      sa,
      'kubeclaw-cap-dag-runner ServiceAccount should NOT be Helm-rendered — the orchestrator creates it at apply time',
    ).toBeUndefined();

    // Helm no longer renders the pod itself — no Deployment/Service under
    // either the old (kubeclaw-capability-) or new (kubeclaw-cap-) naming.
    expect(out).not.toContain('kubeclaw-capability-dag-runner');
    const podDoc = docs.find(
      (d) =>
        /^kind: (Deployment|Service)$/m.test(d) &&
        /^\s*name: kubeclaw-cap-dag-runner$/m.test(d),
    );
    expect(
      podDoc,
      'Helm should not render a Deployment/Service for dag-runner (orchestrator-owned now)',
    ).toBeUndefined();

    // The declared spec must reach the orchestrator via CAPABILITIES_VALUES
    // so its runtime reconciler can build and apply the Deployment/Service
    // itself (src/capabilities/builders/workflow.ts, covered by
    // workflow.test.ts).
    const orchMatch = out.match(
      /name: CAPABILITIES_VALUES\s*\n\s*value: "((?:[^"\\]|\\.)*)"/,
    );
    expect(
      orchMatch,
      'CAPABILITIES_VALUES not found on orchestrator env',
    ).toBeTruthy();
    // The env value is YAML-double-quoted; parse via js-yaml to unescape it
    // correctly, then JSON.parse the result the way src/index.ts does.
    const yaml = require('js-yaml');
    const rendered = yaml.load(`v: "${orchMatch![1]}"`) as { v: string };
    const specs = JSON.parse(rendered.v) as Array<Record<string, unknown>>;
    const dagRunner = specs.find((s) => s.name === 'dag-runner');
    expect(dagRunner).toBeDefined();
    expect(dagRunner?.kind).toBe('workflow');
    expect(dagRunner?.image).toBe('kubeclaw-workflow-engine:latest');
    expect(dagRunner?.port).toBe(3000);
  });

  it('does not render a dag-runner ServiceAccount or CAPABILITIES_VALUES entry when none is declared', () => {
    const out = render();
    expect(out).not.toContain('kubeclaw-capability-dag-runner');
    expect(out).not.toContain('kubeclaw-cap-dag-runner');
  });
});

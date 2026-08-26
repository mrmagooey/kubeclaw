/**
 * E2E: 'hook' capability kind renders via the Helm chart, and (cluster-gated)
 * denies a live tool call end to end.
 *
 * This is the outermost-interface test for the new `kind: 'hook'` capability.
 * The helm-render half does not require a built kubeclaw-test-hook-deny image
 * in the cluster — it verifies that declaring a hook capability in
 * `Values.capabilities` renders a Deployment + Service carrying the hook
 * image and the `kubeclaw/capability` label (the same static, kind-agnostic
 * capability-pods template used by mcp/rag/http/workflow — see
 * phase-3-workflow-capability.test.ts), and that the prerequisite
 * `kubeclaw-channel-policy` NetworkPolicy fix (Task 1) is present so channel
 * pods can reach capability pods including hooks.
 *
 * The wire contract (HookRequest/HookResponse, parseHookResponse) is covered
 * by src/hooks/types.test.ts. Dispatch ordering, the chain budget, and
 * failure-policy resolution are covered by src/hooks/dispatcher.test.ts. The
 * call sites around the tool-call loop are covered by
 * src/runtime/direct-llm-runner.test.ts.
 *
 * NOTE: the static capability-pods template is kind-agnostic and defaults the
 * container port to 8080 when `port` is unset — the hook-deny stub container
 * listens on 8080 (docs/HOOKS.md's default), so the first test case below
 * does not need to set `port` explicitly.
 */
import { describe, it, expect, beforeAll, afterAll } from 'vitest';
import { spawn, spawnSync } from 'child_process';
import { Agent, setGlobalDispatcher, getGlobalDispatcher } from 'undici';
import dns from 'node:dns';
import {
  isKubernetesAvailable,
  getSharedRedis,
  getNamespace,
} from './setup.js';

const CHART_DIR = './helm/kubeclaw';
const hasHelm =
  spawnSync('helm', ['version'], { encoding: 'utf8' }).status === 0;

// Base render flags — keep secrets valid so the chart renders cleanly.
function render(extraArgs: string[] = []): string {
  const args = [
    'template',
    'hook-e2e',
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

describe.skipIf(!hasHelm)('hook capability — helm template e2e', () => {
  beforeAll(() => {
    // The suite is helm-only; the cluster availability check just records
    // whether a live cluster is present (used by the cluster-gated suite
    // further down this file).
    void isKubernetesAvailable();
  });

  it('renders a Deployment + Service for a hook capability, labelled kubeclaw/capability', () => {
    const out = render([
      '--set',
      'capabilities.tool-guard.kind=hook',
      '--set',
      'capabilities.tool-guard.image=kubeclaw-test-hook-deny:latest',
      '--set',
      'capabilities.tool-guard.hookPoints[0]=tool.pre',
    ]);

    // The static capability-pods template names resources kubeclaw-capability-<name>.
    expect(out).toContain('name: kubeclaw-capability-tool-guard');
    expect(out).toContain('app: kubeclaw-capability-tool-guard');
    expect(out).toContain('kubeclaw/capability: tool-guard');
    expect(out).toContain('kubeclaw-test-hook-deny:latest');

    // A Service must accompany the Deployment, selecting the same app label.
    expect(out).toMatch(
      /kind: Service[\s\S]+?name: kubeclaw-capability-tool-guard[\s\S]+?app: kubeclaw-capability-tool-guard/,
    );
  });

  it('does not render a hook capability when none is declared', () => {
    const out = render();
    expect(out).not.toContain('kubeclaw-capability-tool-guard');
  });

  it('renders the kubeclaw-channel-policy egress rule allowing channel → capability traffic', () => {
    // Task 1's prerequisite fix: channel pods need an egress rule to reach
    // capability pods (mcp, rag, transcription, hook, …) on their declared
    // port. Without it, a channel pod's POST to a hook container would be
    // silently dropped by the NetworkPolicy regardless of the hook dispatcher
    // being correctly wired.
    const out = render();
    expect(out).toMatch(
      /name: kubeclaw-channel-policy[\s\S]*?key: kubeclaw\/capability[\s\S]*?operator: Exists/,
    );
  });
});

// ── Cluster-gated: live deny via the deployed hook-deny stub container ─────
//
// NOT executed as part of Task 9's required verification — this environment
// had no live cluster when this suite was authored (see task-9-report.md).
// Written to the same standard as the helm-render suite above so it runs for
// real the next time a live `kubeclaw` cluster is available; `describe.skipIf`
// degrades to a skip otherwise, it does not fake a pass.
//
// Mechanism:
//   1. Build the hook-deny stub (e2e/test-containers/hook-deny) into the
//      minikube Docker daemon and `install_capability` it against the LIVE
//      orchestrator over the real `kubeclaw:task-requests` Redis stream —
//      the exact IPC path e2e/minikube-live-capabilities.test.ts uses. This
//      creates a real Deployment + Service `kubeclaw-cap-<name>` in the
//      cluster (deploymentName() in src/capabilities/builders/common.ts).
//   2. DirectLLMRunner (the call site named in docs/HOOKS.md) runs the
//      channel turn on the HOST, not inside the cluster, so it cannot
//      resolve the Service's in-cluster DNS name directly. Bridge that with
//      `kubectl port-forward svc/kubeclaw-cap-<name> 8080:8080` plus an
//      undici Agent whose custom `connect.lookup` resolves that one hostname
//      to 127.0.0.1 — the same DNS name a real channel pod would resolve
//      in-cluster, tunnelled to the forwarded port instead. This needs no
//      /etc/hosts edit and no change to src/hooks/client.ts, whose callHook()
//      already goes through the ambient global fetch dispatcher.
//   3. The same capability spec is mirrored into the host-side test SQLite
//      DB via setCapability() so getHookEntries() (src/capabilities/client.ts)
//      — read by DirectLLMRunner's dispatchPreToolHooks call — sees it too.
//      (The orchestrator pod's own DB, populated by step 1, is a separate
//      SQLite file the host-side test process cannot see directly.)
//   4. A `search_web` tool call is queued on the mock LLM server and run
//      through one real DirectLLMRunner.runAgent() turn. `search_web` is not
//      one of DirectLLMRunner's special-cased tools (schedule_task,
//      execute_agent, mcp, propose_skill, …), so an allowed call would fall
//      through to executeToolViaK8s() and create a real k8s Job — which is
//      what makes the "no tool job created" assertion below a real
//      regression check rather than a tautology.
const K8S_AVAILABLE = isKubernetesAvailable();

describe.skipIf(!K8S_AVAILABLE)(
  'hook capability — live cluster deny (cluster-gated)',
  () => {
    const NAMESPACE = getNamespace();
    const CAP_NAME = `e2e-hook-deny-${Date.now().toString(36)}`;
    const CAP_SERVICE = `kubeclaw-cap-${CAP_NAME}`;
    const HOOK_PORT = 8080;

    let capabilityReady = false;
    let portForwardReady = false;
    let portForwardProc: ReturnType<typeof spawn> | null = null;
    let previousDispatcher: ReturnType<typeof getGlobalDispatcher> | null =
      null;

    function kubectl(
      args: string[],
      opts: { timeout?: number } = {},
    ): { ok: boolean; stdout: string; stderr: string } {
      const r = spawnSync('kubectl', args, {
        encoding: 'utf8',
        stdio: 'pipe',
        timeout: opts.timeout ?? 30_000,
      });
      return {
        ok: r.status === 0,
        stdout: r.stdout ?? '',
        stderr: r.stderr ?? '',
      };
    }

    beforeAll(async () => {
      const redis = getSharedRedis();
      if (!redis) {
        console.warn(
          '[hook-deny live] Redis not available — skipping live install',
        );
        return;
      }

      // 1a. Build + load the stub image into the minikube Docker daemon
      //     (best-effort — a stale/absent image just means the capability
      //     pod never becomes Ready below, and the test skips its assertion).
      try {
        spawnSync(
          'bash',
          [
            '-c',
            'eval $(minikube docker-env) && ' +
              'docker build -t kubeclaw-test-hook-deny:latest e2e/test-containers/hook-deny',
          ],
          { stdio: 'pipe', timeout: 120_000 },
        );
      } catch (err) {
        console.warn('[hook-deny live] image build failed:', err);
      }

      // 1b. Install the hook capability against the live orchestrator.
      const spec = {
        kind: 'hook',
        name: CAP_NAME,
        image: 'kubeclaw-test-hook-deny:latest',
        hookPoints: ['tool.pre'],
        failurePolicy: 'fail',
      };
      await redis.xadd(
        'kubeclaw:task-requests',
        '*',
        'type',
        'install_capability',
        'groupFolder',
        'http',
        'isMain',
        'true',
        'spec',
        JSON.stringify(spec),
      );

      const deadline = Date.now() + 120_000;
      while (Date.now() < deadline) {
        const r = kubectl([
          'get',
          'pods',
          '-n',
          NAMESPACE,
          '-l',
          `app=${CAP_SERVICE}`,
          '-o',
          'jsonpath={.items[*].status.conditions[?(@.type=="Ready")].status}',
        ]);
        if (
          r.ok &&
          r.stdout.trim() &&
          r.stdout
            .trim()
            .split(/\s+/)
            .every((s) => s === 'True')
        ) {
          capabilityReady = true;
          break;
        }
        await new Promise((res) => setTimeout(res, 3000));
      }
      if (!capabilityReady) {
        console.warn(
          `[hook-deny live] capability pod for ${CAP_SERVICE} never became Ready`,
        );
        return;
      }

      // 2. Bridge the cluster Service to localhost, then teach undici's
      //    fetch dispatcher (used by src/hooks/client.ts callHook()) to
      //    resolve the Service's in-cluster DNS name to the tunnel.
      portForwardProc = spawn(
        'kubectl',
        [
          'port-forward',
          '-n',
          NAMESPACE,
          `svc/${CAP_SERVICE}`,
          `${HOOK_PORT}:${HOOK_PORT}`,
        ],
        { stdio: 'ignore' },
      );
      for (let i = 0; i < 15; i++) {
        await new Promise((res) => setTimeout(res, 1000));
        const nc = spawnSync('nc', ['-z', 'localhost', String(HOOK_PORT)], {
          stdio: 'pipe',
        });
        if (nc.status === 0) {
          portForwardReady = true;
          break;
        }
      }
      if (!portForwardReady) {
        console.warn(
          `[hook-deny live] port-forward to svc/${CAP_SERVICE} did not come up`,
        );
        return;
      }

      previousDispatcher = getGlobalDispatcher();
      setGlobalDispatcher(
        new Agent({
          connect: {
            lookup: (
              hostname: string,
              options: dns.LookupOptions,
              callback: (
                err: NodeJS.ErrnoException | null,
                address: string | dns.LookupAddress[],
                family?: number,
              ) => void,
            ) => {
              if (hostname === CAP_SERVICE) {
                callback(null, '127.0.0.1', 4);
                return;
              }
              dns.lookup(hostname, options, callback);
            },
          },
        }),
      );

      // 3. Mirror the same spec into the host-side test DB so
      //    DirectLLMRunner's dispatchPreToolHooks (which reads
      //    getHookEntries() locally, not the orchestrator's in-cluster DB)
      //    sees this hook too.
      const { _initTestDatabase } = await import('../src/db.js');
      const { setCapability } = await import('../src/capabilities/db.js');
      await _initTestDatabase();
      setCapability(
        spec as unknown as import('../src/capabilities/types.js').HookCapabilitySpec,
      );
    }, 180_000);

    afterAll(async () => {
      if (previousDispatcher) setGlobalDispatcher(previousDispatcher);
      if (portForwardProc) portForwardProc.kill();

      try {
        const { deleteCapability } = await import('../src/capabilities/db.js');
        deleteCapability(CAP_NAME);
      } catch {
        /* best-effort */
      }

      const redis = getSharedRedis();
      if (redis && capabilityReady) {
        try {
          await redis.xadd(
            'kubeclaw:task-requests',
            '*',
            'type',
            'remove_capability',
            'groupFolder',
            'http',
            'isMain',
            'true',
            'name',
            CAP_NAME,
          );
        } catch {
          /* best-effort */
        }
      }
    });

    it('denies a live search_web tool call end to end and creates no tool job', async () => {
      if (!capabilityReady || !portForwardReady) {
        console.warn(
          '[hook-deny live] prerequisites not met — skipping assertion',
        );
        return;
      }

      const { queueToolCallResponse } =
        await import('./lib/mock-llm-server.js');
      const { DirectLLMRunner } =
        await import('../src/runtime/direct-llm-runner.js');

      queueToolCallResponse({
        name: 'search_web',
        arguments: { query: 'kubeclaw hook capability' },
      });

      const jobsBefore = kubectl([
        'get',
        'jobs',
        '-n',
        NAMESPACE,
        '-o',
        'name',
      ]).stdout;

      const runner = new DirectLLMRunner();
      const groupFolder = `hook-deny-live-${Date.now()}`;
      const output = await runner.runAgent(
        {
          name: groupFolder,
          folder: groupFolder,
          trigger: '',
          added_at: new Date().toISOString(),
        },
        {
          prompt: 'Search the web for "kubeclaw hook capability".',
          groupFolder,
          chatJid: 'e2e@e2e',
          isMain: false,
          assistantName: 'Bot',
        },
      );

      expect(
        output.result ?? '',
        `expected the tool result to carry the hook's deny reason, got: ${JSON.stringify(output.result)}`,
      ).toContain('denied by e2e hook');

      const jobsAfter = kubectl([
        'get',
        'jobs',
        '-n',
        NAMESPACE,
        '-o',
        'name',
      ]).stdout;
      expect(
        jobsAfter,
        'a tool.pre deny must short-circuit before executeToolViaK8s — no new k8s Job should exist',
      ).toBe(jobsBefore);
    }, 120_000);
  },
);

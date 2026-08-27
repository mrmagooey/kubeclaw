/**
 * E2E: sweepStaleAutoTools() prunes idle auto-acquired tools
 * (src/tool-selection/sweep.ts).
 *
 * Unit tests (src/tool-selection/sweep.test.ts) already cover the pure
 * function against an in-memory DB with a fake `reconcile`. This file drives
 * the *real* production wiring end to end: the orchestrator's hourly
 * setInterval (src/index.ts:1000-1020, calling sweepStaleAutoTools with
 * AUTO_TOOL_TTL_MS / AUTO_TOOL_SWEEP_MS), the real SQLite tables on the
 * `store` PVC, real removeTool() deletes from tool_overrides, and the real
 * ToolReconciler applying a server-side ConfigMap update.
 *
 * Verified in source before writing these assertions:
 *   - sweep.ts's sweepStaleAutoTools() calls pruneStaleAutoTools() (deletes
 *     only from auto_tool_meta), then removeTool({name}) for each pruned
 *     name (deletes from tool_overrides too), then reconcile() once iff
 *     anything was pruned.
 *   - pruneStaleAutoTools() only ever looks at auto_tool_meta rows — a tool
 *     that was never recorded there (manually registered via admin-shell's
 *     registerTool(), or a Helm-baseline catalog tool) can never be pruned,
 *     no matter how old its tool_overrides row is.
 *   - The reconciler (src/tools/reconciler.ts + src/index.ts ~889-937)
 *     server-side-applies the merged catalog to the `kubeclaw-tools`
 *     ConfigMap (data key `tools.json`) — this is the K8s resource that
 *     must reflect the prune, not just the DB row.
 *   - AUTO_TOOL_TTL_MS / AUTO_TOOL_SWEEP_MS are read from the environment at
 *     startup (src/index.ts:991-996) with 14d/1h defaults; this suite's helm
 *     values wiring (helm/kubeclaw/templates/orchestrator.yaml,
 *     values.yaml: orchestrator.autoToolTtlMs/autoToolSweepMs) lets the test
 *     set both to a few seconds so the real interval fires within the test
 *     budget instead of waiting 14 days.
 *
 * Fixture rows are written directly via kubectl exec + sql.js (same pattern
 * as e2e/tool-selection-provenance.test.ts and e2e/specialist-catalog.test.ts)
 * rather than driving the LLM-based discovery path — that path is covered by
 * e2e/dynamic-tool-selection-discovery.test.ts (owned by another agent, not
 * touched here). This file is scoped to the sweep/prune behavior itself.
 *
 * IMPORTANT — why we stop the orchestrator before seeding (found by empirical
 * repro, not just reading source): src/db.ts uses sql.js, an in-memory SQLite
 * engine. Persisting a change is always a *full* `db.export()` +
 * `fs.writeFileSync` of the whole file (src/db.ts saveDatabase()); loading is
 * always a full `fs.readFileSync` at process start. There is no live reload —
 * a running process never notices a file changed out from under it.
 *
 * The orchestrator has a capability health-probe loop (PROBE_INTERVAL_MS =
 * 30_000 in src/capabilities/health.ts) that calls updateCapabilityStatus()
 * on every tick for every installed capability (two are installed by
 * default: database, filesystem), and that function unconditionally calls
 * saveDatabase() (src/capabilities/db.ts). So at least once every 30s, the
 * live orchestrator flushes its *entire* in-memory DB back to disk — using
 * whatever it has in memory, which does NOT include rows written by some
 * other process.
 *
 * Originally this test seeded fixtures via `kubectl exec` into the
 * *already-running* orchestrator pod (a second, independent sql.js process
 * touching the same file) and then did a plain `kubectl rollout restart`.
 * Repro confirmed two independent ways this loses the seed:
 *   1. Even with zero restart involved, seeding into a live pod and
 *      re-reading the file 20-30s later shows the rows gone — the pod's own
 *      health-probe tick clobbered them.
 *   2. A rollout restart makes it worse: Kubernetes' default Deployment
 *      strategy (maxSurge=25%, maxUnavailable=25%) brings up a new pod
 *      *before* killing the old one for a single-replica Deployment
 *      (confirmed via `kubectl get pods` showing two orchestrator pods
 *      simultaneously mid-restart) — so the outgoing pod's health-probe loop
 *      keeps ticking (and clobbering) throughout the whole overlap window.
 *
 * Fix: scale the orchestrator to 0 replicas (no live sql.js process exists
 * to race with), seed via a short-lived helper Pod that mounts the same
 * `kubeclaw-store` PVC, delete the helper pod, then scale back to 1. The
 * fresh orchestrator process's initDatabase() is the *only* reader/writer of
 * the file for its whole lifetime, so the seed survives deterministically.
 */
import { describe, it, expect, beforeAll, afterAll } from 'vitest';
import { spawnSync } from 'node:child_process';
import {
  setupTestCluster,
  type ClusterHandle,
} from './lib/per-test-cluster.js';
import { isKubernetesAvailable, waitFor } from './setup.js';

const NAMESPACE = 'kubeclaw-e2e-tsa-sweep';
const STALE_TOOL = 'e2e_stale_auto_tool';
const MANUAL_TOOL = 'e2e_manual_tool';
const ORCHESTRATOR_DEPLOYMENT = 'deployment/kubeclaw-orchestrator';
const SEED_HELPER_POD = 'e2e-seed-helper';
// Same image the orchestrator Deployment runs (helm/kubeclaw/values.yaml
// image.tag=latest, no registry by default) — already loaded into minikube
// by e2e/global-setup.ts, so this never triggers a pull.
const ORCHESTRATOR_IMAGE = 'kubeclaw-orchestrator:latest';

// TTL well under the sweep interval, and fixtures seeded far enough in the
// past that they are already stale the instant the DB rows exist — no need
// to wait out the TTL itself, only the sweep interval tick.
const AUTO_TOOL_TTL_MS = 2_000;
const AUTO_TOOL_SWEEP_MS = 30_000;

const shouldSkip = !isKubernetesAvailable();

// ─── kubectl / sqlite-in-pod helpers ────────────────────────────────────────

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

/**
 * Run a node script inside a pod/deployment via `kubectl exec`. `target`
 * defaults to the orchestrator Deployment (used for post-boot DB reads); the
 * seeding step instead targets the standalone helper pod (see module doc
 * comment for why: the orchestrator process must not be alive while we seed).
 */
function sqliteInOrchestrator(
  script: string,
  target: string = ORCHESTRATOR_DEPLOYMENT,
): string {
  let lastErr = '';
  for (let attempt = 0; attempt < 5; attempt++) {
    const r = spawnSync(
      'kubectl',
      ['-n', NAMESPACE, 'exec', target, '-c', 'orchestrator', '--', 'node', '-e', script],
      { encoding: 'utf8', stdio: 'pipe', timeout: 30_000 },
    );
    if (r.status === 0) return (r.stdout ?? '').trim();
    lastErr = `stdout: ${r.stdout}\nstderr: ${r.stderr}`;
    if (
      !/pods .* not found|connection refused|no Ready pods|error: unable to upgrade/i.test(
        r.stderr ?? '',
      )
    )
      break;
    spawnSync('sleep', ['3']);
  }
  throw new Error(`kubectl exec node script failed:\n${lastErr}`);
}

const DB_PRELUDE = `
  const fs = require('node:fs');
  async function withDb(fn) {
    const initSqlJs = require('/app/node_modules/sql.js');
    const SQL = await initSqlJs();
    const candidates = ['/app/store/messages.db', '/app/store/db.sqlite', '/app/groups/db.sqlite'];
    let dbPath = null;
    for (const p of candidates) { if (fs.existsSync(p)) { dbPath = p; break; } }
    if (!dbPath) { console.error('no-db-found'); process.exit(1); }
    const data = fs.readFileSync(dbPath);
    const db = new SQL.Database(new Uint8Array(data));
    return fn(db, dbPath);
  }
`;

function toolSpecJson(name: string): string {
  return JSON.stringify({
    name,
    description: 'e2e fixture tool',
    parameters: {},
    image: 'busybox:latest',
    pattern: 'file',
  });
}

/** Seed STALE_TOOL (registered + recorded as an auto-tool, last used long
 * ago — already past AUTO_TOOL_TTL_MS) and MANUAL_TOOL (registered, but
 * never recorded in auto_tool_meta — mirrors admin-shell registration).
 * Must run against SEED_HELPER_POD while the orchestrator is scaled to 0 —
 * see the module doc comment for why. */
function seedFixtures(): void {
  const now = Date.now();
  const longAgo = now - 100_000; // 100s ago, well past the 2s TTL
  const script = `
    ${DB_PRELUDE}
    withDb((db, dbPath) => {
      db.run('INSERT OR REPLACE INTO tool_overrides (name, spec_json, created_at, updated_at) VALUES (?, ?, ?, ?)',
        [${JSON.stringify(STALE_TOOL)}, ${JSON.stringify(toolSpecJson(STALE_TOOL))}, ${longAgo}, ${longAgo}]);
      db.run('INSERT OR REPLACE INTO tool_overrides (name, spec_json, created_at, updated_at) VALUES (?, ?, ?, ?)',
        [${JSON.stringify(MANUAL_TOOL)}, ${JSON.stringify(toolSpecJson(MANUAL_TOOL))}, ${now}, ${now}]);
      db.run(
        'INSERT OR REPLACE INTO auto_tool_meta (name, provenance, scope_group, source_digest, acquired_at, last_used_at, transcript) VALUES (?, ?, ?, ?, ?, ?, ?)',
        [${JSON.stringify(STALE_TOOL)}, 'discovered', 'e2e-group', null, ${longAgo}, ${longAgo}, null]
      );
      fs.writeFileSync(dbPath, Buffer.from(db.export()));
      console.log('ok');
    }).catch(e => { console.error(e.message); process.exit(1); });
  `;
  const result = sqliteInOrchestrator(script, SEED_HELPER_POD);
  if (!result.includes('ok')) throw new Error(`seedFixtures failed: ${result}`);
}

// ─── Orchestrator stop/seed/start (avoids the sql.js single-writer race) ────

function scaleOrchestrator(replicas: number): void {
  const r = kubectl([
    'scale',
    ORCHESTRATOR_DEPLOYMENT,
    '-n',
    NAMESPACE,
    `--replicas=${replicas}`,
  ]);
  if (!r.ok) throw new Error(`scale to ${replicas} failed: ${r.stderr}`);
}

async function waitForOrchestratorPodCount(
  count: number,
  timeoutMs = 60_000,
): Promise<void> {
  await waitFor(
    () => {
      const r = kubectl([
        '-n',
        NAMESPACE,
        'get',
        'pods',
        '-l',
        'app=kubeclaw-orchestrator',
        '--no-headers',
      ]);
      const lines = r.stdout.trim() ? r.stdout.trim().split('\n') : [];
      return lines.length === count;
    },
    timeoutMs,
    2_000,
  );
}

/** Bring up a standalone pod mounting the same `kubeclaw-store` PVC the
 * orchestrator uses, so fixture seeding has exclusive access to the file. */
function applySeedHelperPod(): void {
  const manifest = `apiVersion: v1
kind: Pod
metadata:
  name: ${SEED_HELPER_POD}
  namespace: ${NAMESPACE}
spec:
  restartPolicy: Never
  containers:
    - name: orchestrator
      image: ${ORCHESTRATOR_IMAGE}
      imagePullPolicy: IfNotPresent
      command: ["sleep", "600"]
      volumeMounts:
        - name: store
          mountPath: /app/store
  volumes:
    - name: store
      persistentVolumeClaim:
        claimName: kubeclaw-store
`;
  const r = spawnSync('kubectl', ['apply', '-f', '-'], {
    input: manifest,
    encoding: 'utf8',
    stdio: ['pipe', 'pipe', 'pipe'],
    timeout: 30_000,
  });
  if (r.status !== 0)
    throw new Error(`apply seed helper pod failed: ${r.stderr}`);
}

async function waitForSeedHelperPodReady(timeoutMs = 60_000): Promise<void> {
  const r = kubectl(
    [
      '-n',
      NAMESPACE,
      'wait',
      '--for=condition=Ready',
      `pod/${SEED_HELPER_POD}`,
      `--timeout=${Math.floor(timeoutMs / 1000)}s`,
    ],
    { timeout: timeoutMs + 10_000 },
  );
  if (!r.ok) throw new Error(`seed helper pod never Ready: ${r.stderr}`);
}

function deleteSeedHelperPod(): void {
  kubectl(
    [
      '-n',
      NAMESPACE,
      'delete',
      'pod',
      SEED_HELPER_POD,
      '--ignore-not-found',
      '--grace-period=0',
      '--force',
    ],
    { timeout: 30_000 },
  );
}

function autoToolMetaExists(name: string): boolean {
  const script = `
    ${DB_PRELUDE}
    withDb((db) => {
      const r = db.exec('SELECT 1 FROM auto_tool_meta WHERE name = ?', [${JSON.stringify(name)}]);
      console.log(r.length > 0 && r[0].values.length > 0 ? 'yes' : 'no');
    }).catch(e => { console.error(e.message); process.exit(1); });
  `;
  return sqliteInOrchestrator(script).trim() === 'yes';
}

function toolOverrideExists(name: string): boolean {
  const script = `
    ${DB_PRELUDE}
    withDb((db) => {
      const r = db.exec('SELECT 1 FROM tool_overrides WHERE name = ?', [${JSON.stringify(name)}]);
      console.log(r.length > 0 && r[0].values.length > 0 ? 'yes' : 'no');
    }).catch(e => { console.error(e.message); process.exit(1); });
  `;
  return sqliteInOrchestrator(script).trim() === 'yes';
}

/** Names present in the live `kubeclaw-tools` ConfigMap (data key
 * `tools.json`, rendered by ToolReconciler — see src/tools/reconciler.ts). */
function configMapToolNames(): Set<string> {
  const r = kubectl([
    'get',
    'configmap',
    'kubeclaw-tools',
    '-n',
    NAMESPACE,
    '-o',
    'jsonpath={.data.tools\\.json}',
  ]);
  if (!r.ok || !r.stdout.trim()) return new Set();
  const parsed = JSON.parse(r.stdout) as { tools: Array<{ name: string }> };
  return new Set(parsed.tools.map((t) => t.name));
}

async function waitForOrchestratorRolloutReady(
  timeoutMs = 150_000,
): Promise<void> {
  const status = kubectl(
    [
      'rollout',
      'status',
      ORCHESTRATOR_DEPLOYMENT,
      '-n',
      NAMESPACE,
      `--timeout=${Math.floor(timeoutMs / 1000)}s`,
    ],
    { timeout: timeoutMs + 10_000 },
  );
  if (!status.ok) throw new Error(`rollout status failed: ${status.stderr}`);
}

// ─── Suite state ────────────────────────────────────────────────────────────

interface SuiteState {
  beforeConfigMapNames: Set<string>;
  afterAutoToolMetaHasStale: boolean;
  afterToolOverridesHasStale: boolean;
  afterToolOverridesHasManual: boolean;
  afterConfigMapNames: Set<string>;
}

const state: SuiteState = {
  beforeConfigMapNames: new Set(),
  afterAutoToolMetaHasStale: true,
  afterToolOverridesHasStale: true,
  afterToolOverridesHasManual: false,
  afterConfigMapNames: new Set(),
};

// ─── Suite ──────────────────────────────────────────────────────────────────

describe('tool-selection sweep (e2e)', () => {
  let cluster: ClusterHandle | null = null;

  beforeAll(async () => {
    if (shouldSkip) return;

    cluster = await setupTestCluster({
      namespace: NAMESPACE,
      extraSet: [
        `orchestrator.autoToolTtlMs=${AUTO_TOOL_TTL_MS}`,
        `orchestrator.autoToolSweepMs=${AUTO_TOOL_SWEEP_MS}`,
      ],
      waitForReady: ['orchestrator', 'redis'],
      quiet: true,
    });

    // Stop the orchestrator entirely before touching its SQLite file — a
    // live process would clobber our seed within ~30s via its own
    // capability-health-probe save loop (see module doc comment).
    scaleOrchestrator(0);
    await waitForOrchestratorPodCount(0);

    // Seed via a standalone helper pod, not the (now-stopped) orchestrator —
    // there is no live sql.js process to race against.
    applySeedHelperPod();
    await waitForSeedHelperPodReady();
    try {
      seedFixtures();
    } finally {
      deleteSeedHelperPod();
    }

    // Scale back up. `extraSet` values (tiny TTL/sweep) were already baked
    // into the Deployment by the initial helm install in setupTestCluster(),
    // so this fresh process boots with them and, per src/index.ts:929-931,
    // awaits a full toolReconciler.apply() reflecting both fixtures before
    // continuing to start its sweep setInterval.
    scaleOrchestrator(1);
    await waitForOrchestratorRolloutReady();

    // Capture "before" state — poll rather than a single read, since pod
    // Ready (src/index.ts readyz: healthRedisReady && healthGroupsLoaded,
    // both set early) does not itself guarantee the startup tools-ConfigMap
    // reconcile a few hundred lines later has finished yet. Bounded well
    // under the 30s sweep interval so we still observe the pre-sweep state.
    await waitFor(
      () => {
        const names = configMapToolNames();
        return names.has(STALE_TOOL) && names.has(MANUAL_TOOL);
      },
      25_000,
      2_000,
    ).catch(() => {
      // Let the assertion below report the actual (missing) state instead of
      // throwing here — a timeout means the precondition genuinely failed.
    });
    state.beforeConfigMapNames = configMapToolNames();

    // Wait past (at least) one sweep tick for the prune + reconcile to land.
    await waitFor(
      () => !configMapToolNames().has(STALE_TOOL),
      AUTO_TOOL_SWEEP_MS + 45_000,
      3_000,
    );

    state.afterAutoToolMetaHasStale = autoToolMetaExists(STALE_TOOL);
    state.afterToolOverridesHasStale = toolOverrideExists(STALE_TOOL);
    state.afterToolOverridesHasManual = toolOverrideExists(MANUAL_TOOL);
    state.afterConfigMapNames = configMapToolNames();
  }, 600_000);

  afterAll(async () => {
    if (cluster) await cluster.teardown();
  }, 120_000);

  it.skipIf(shouldSkip)(
    'before the sweep runs, both the auto-acquired and manually-registered tools are live in the kubeclaw-tools ConfigMap',
    () => {
      expect(state.beforeConfigMapNames.has(STALE_TOOL)).toBe(true);
      expect(state.beforeConfigMapNames.has(MANUAL_TOOL)).toBe(true);
    },
  );

  it.skipIf(shouldSkip)(
    'the sweep prunes the stale auto-acquired tool from auto_tool_meta',
    () => {
      expect(state.afterAutoToolMetaHasStale).toBe(false);
    },
  );

  it.skipIf(shouldSkip)(
    'the sweep removes the stale tool from tool_overrides too, not just auto_tool_meta',
    () => {
      expect(state.afterToolOverridesHasStale).toBe(false);
    },
  );

  it.skipIf(shouldSkip)(
    'the sweep does not prune the manually-registered tool (it was never recorded as an auto-tool)',
    () => {
      expect(state.afterToolOverridesHasManual).toBe(true);
    },
  );

  it.skipIf(shouldSkip)(
    'the sweep updates the live kubeclaw-tools ConfigMap: stale tool gone, manual tool still present',
    () => {
      expect(state.afterConfigMapNames.has(STALE_TOOL)).toBe(false);
      expect(state.afterConfigMapNames.has(MANUAL_TOOL)).toBe(true);
    },
  );
});

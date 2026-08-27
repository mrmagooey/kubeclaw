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

function sqliteInOrchestrator(script: string): string {
  let lastErr = '';
  for (let attempt = 0; attempt < 5; attempt++) {
    const r = spawnSync(
      'kubectl',
      [
        '-n',
        NAMESPACE,
        'exec',
        'deployment/kubeclaw-orchestrator',
        '-c',
        'orchestrator',
        '--',
        'node',
        '-e',
        script,
      ],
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
 * never recorded in auto_tool_meta — mirrors admin-shell registration). */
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
  const result = sqliteInOrchestrator(script);
  if (!result.includes('ok')) throw new Error(`seedFixtures failed: ${result}`);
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

async function restartOrchestratorAndWait(timeoutMs = 150_000): Promise<void> {
  const restart = kubectl([
    'rollout',
    'restart',
    'deployment/kubeclaw-orchestrator',
    '-n',
    NAMESPACE,
  ]);
  if (!restart.ok) throw new Error(`rollout restart failed: ${restart.stderr}`);
  const status = kubectl(
    [
      'rollout',
      'status',
      'deployment/kubeclaw-orchestrator',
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

    seedFixtures();

    // Restart so the fresh process (a) picks up the tiny TTL/sweep env vars
    // and starts its setInterval clock at a known point, and (b) runs its
    // startup toolReconciler.apply() reflecting both fixtures in the
    // kubeclaw-tools ConfigMap before any sweep tick can prune anything.
    await restartOrchestratorAndWait();

    // Capture "before" state promptly after Ready — well inside the 30s
    // sweep window, before the first tick can have fired.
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

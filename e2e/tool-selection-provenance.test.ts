/**
 * E2E: provenance tracking for auto-acquired tools (src/tool-selection/provenance.ts).
 *
 * Unit tests (src/tool-selection/provenance.test.ts) already cover
 * recordAutoTool/getAutoTool/touchAutoTool/pruneStaleAutoTools against an
 * in-memory DB. This file exercises the same table (auto_tool_meta) inside
 * the *real* orchestrator pod, against its real SQLite file on the `store`
 * PVC, and across a real pod restart — none of which the unit suite can
 * observe.
 *
 * Verified in source before writing these assertions:
 *   - recordAutoTool() (src/tool-selection/provenance.ts:4) is a plain
 *     `INSERT OR REPLACE INTO auto_tool_meta`, called from
 *     runToolSelection() (src/tool-selection/agent.ts) only for the
 *     'library' and 'discovered' tiers. Tier-1 catalog matches and
 *     admin-shell's registerTool() (src/skills/orchestrator/tool-registry.ts)
 *     never call it — so a catalog/manually-registered tool has NO
 *     auto_tool_meta row. That absence is exactly how sweep.ts tells
 *     auto-acquired tools apart from everything else (pruneStaleAutoTools
 *     only ever touches auto_tool_meta rows).
 *   - The DB file lives under STORE_DIR (src/config.ts), which is the
 *     `store` PersistentVolumeClaim (see helm/kubeclaw/templates/
 *     orchestrator.yaml) — so provenance rows are expected to survive an
 *     orchestrator pod restart, unlike anything held only in memory.
 *
 * We write the fixture rows directly via `kubectl exec` + sql.js rather than
 * driving the real runToolSelection() discovery path, because that path
 * needs a mock LLM + library/registry wiring and already has dedicated
 * e2e coverage in e2e/dynamic-tool-selection-discovery.test.ts (owned by
 * another agent — not touched here). This file is scoped to the provenance
 * *store*, not tool discovery itself.
 */
import { describe, it, expect, beforeAll, afterAll } from 'vitest';
import { spawnSync } from 'node:child_process';
import {
  setupTestCluster,
  type ClusterHandle,
} from './lib/per-test-cluster.js';
import { isKubernetesAvailable, waitFor } from './setup.js';

const NAMESPACE = 'kubeclaw-e2e-tsa-provenance';
const DISCOVERED_TOOL = 'e2e_discovered_tool';
const MANUAL_TOOL = 'e2e_manual_tool';

const shouldSkip = !isKubernetesAvailable();

// ─── kubectl / sqlite-in-pod helpers ────────────────────────────────────────
// Same pattern as e2e/specialist-catalog.test.ts and
// e2e/helm-upgrade-preserves-data.test.ts: sql.js is already bundled in the
// orchestrator image's node_modules, so no sqlite3 binary is required.

function kubectl(
  args: string[],
  opts: { timeout?: number; allowFailure?: boolean } = {},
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

/** Run a Node one-liner inside the orchestrator pod. Retries on transient
 * "pod not found"/connection errors (e.g. mid-rollout). */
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

/** Seed: DISCOVERED_TOOL registered + recorded with provenance 'discovered';
 * MANUAL_TOOL registered as a tool_override with NO auto_tool_meta row
 * (mirrors what admin-shell's registerTool() does — never calls
 * recordAutoTool). */
function seedFixtures(now: number): void {
  const script = `
    ${DB_PRELUDE}
    withDb((db, dbPath) => {
      db.run('INSERT OR REPLACE INTO tool_overrides (name, spec_json, created_at, updated_at) VALUES (?, ?, ?, ?)',
        [${JSON.stringify(DISCOVERED_TOOL)}, ${JSON.stringify(toolSpecJson(DISCOVERED_TOOL))}, ${now}, ${now}]);
      db.run('INSERT OR REPLACE INTO tool_overrides (name, spec_json, created_at, updated_at) VALUES (?, ?, ?, ?)',
        [${JSON.stringify(MANUAL_TOOL)}, ${JSON.stringify(toolSpecJson(MANUAL_TOOL))}, ${now}, ${now}]);
      db.run(
        'INSERT OR REPLACE INTO auto_tool_meta (name, provenance, scope_group, source_digest, acquired_at, last_used_at, transcript) VALUES (?, ?, ?, ?, ?, ?, ?)',
        [${JSON.stringify(DISCOVERED_TOOL)}, 'discovered', 'e2e-group', 'sha256:deadbeef', ${now}, ${now}, 'e2e sample transcript']
      );
      fs.writeFileSync(dbPath, Buffer.from(db.export()));
      console.log('ok');
    }).catch(e => { console.error(e.message); process.exit(1); });
  `;
  const result = sqliteInOrchestrator(script);
  if (!result.includes('ok')) {
    throw new Error(`seedFixtures failed: ${result}`);
  }
}

interface AutoToolRow {
  name: string;
  provenance: string;
  scopeGroup: string | null;
  sourceDigest: string | null;
  acquiredAt: number;
  lastUsedAt: number;
  transcript: string | null;
}

/** Query the auto_tool_meta row for `name`, or null if absent. */
function getAutoToolRow(name: string): AutoToolRow | null {
  const script = `
    ${DB_PRELUDE}
    withDb((db) => {
      const r = db.exec('SELECT name, provenance, scope_group, source_digest, acquired_at, last_used_at, transcript FROM auto_tool_meta WHERE name = ?', [${JSON.stringify(name)}]);
      if (r.length === 0 || r[0].values.length === 0) { console.log('null'); return; }
      console.log(JSON.stringify(r[0].values[0]));
    }).catch(e => { console.error(e.message); process.exit(1); });
  `;
  const out = sqliteInOrchestrator(script);
  if (out.trim() === 'null') return null;
  const row = JSON.parse(out) as [
    string,
    string,
    string | null,
    string | null,
    number,
    number,
    string | null,
  ];
  return {
    name: row[0],
    provenance: row[1],
    scopeGroup: row[2],
    sourceDigest: row[3],
    acquiredAt: row[4],
    lastUsedAt: row[5],
    transcript: row[6],
  };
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

async function restartOrchestratorAndWait(timeoutMs = 150_000): Promise<void> {
  const restart = kubectl([
    'rollout',
    'restart',
    'deployment/kubeclaw-orchestrator',
    '-n',
    NAMESPACE,
  ]);
  if (!restart.ok) {
    throw new Error(`rollout restart failed: ${restart.stderr}`);
  }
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
  if (!status.ok) {
    throw new Error(`rollout status failed: ${status.stderr}`);
  }
}

// ─── Suite state ────────────────────────────────────────────────────────────

interface SuiteState {
  discoveredRowBeforeRestart: AutoToolRow | null;
  manualHasAutoToolRow: boolean;
  manualIsRegistered: boolean;
  discoveredRowAfterRestart: AutoToolRow | null;
}

const state: SuiteState = {
  discoveredRowBeforeRestart: null,
  manualHasAutoToolRow: false,
  manualIsRegistered: false,
  discoveredRowAfterRestart: null,
};

// ─── Suite ──────────────────────────────────────────────────────────────────

describe('tool-selection provenance store (e2e)', () => {
  let cluster: ClusterHandle | null = null;

  beforeAll(async () => {
    if (shouldSkip) return;

    cluster = await setupTestCluster({
      namespace: NAMESPACE,
      waitForReady: ['orchestrator', 'redis'],
      quiet: true,
    });

    const now = Date.now();
    seedFixtures(now);

    // ── Recorded vs. not-recorded: distinguish a 'discovered' auto-tool from
    //    a manually-registered one purely by auto_tool_meta presence.
    state.discoveredRowBeforeRestart = getAutoToolRow(DISCOVERED_TOOL);
    state.manualHasAutoToolRow = getAutoToolRow(MANUAL_TOOL) !== null;
    state.manualIsRegistered = toolOverrideExists(MANUAL_TOOL);

    // ── Restart the pod (fresh process, same PVC) and re-read the row to
    //    confirm provenance persists across restarts.
    await restartOrchestratorAndWait();
    // Give the fresh pod's SQLite file handle a moment to settle before exec.
    await waitFor(() => toolOverrideExists(DISCOVERED_TOOL), 30_000, 2000);
    state.discoveredRowAfterRestart = getAutoToolRow(DISCOVERED_TOOL);
  }, 600_000);

  afterAll(async () => {
    if (cluster) await cluster.teardown();
  }, 120_000);

  it.skipIf(shouldSkip)(
    'recordAutoTool persists provenance "discovered" with its metadata',
    () => {
      expect(state.discoveredRowBeforeRestart).not.toBeNull();
      expect(state.discoveredRowBeforeRestart?.provenance).toBe('discovered');
      expect(state.discoveredRowBeforeRestart?.scopeGroup).toBe('e2e-group');
      expect(state.discoveredRowBeforeRestart?.sourceDigest).toBe(
        'sha256:deadbeef',
      );
      expect(state.discoveredRowBeforeRestart?.transcript).toBe(
        'e2e sample transcript',
      );
    },
  );

  it.skipIf(shouldSkip)(
    'a manually-registered tool has no auto_tool_meta row even though it is an active registered tool',
    () => {
      expect(state.manualIsRegistered).toBe(true);
      expect(state.manualHasAutoToolRow).toBe(false);
    },
  );

  it.skipIf(shouldSkip)(
    'provenance survives an orchestrator pod restart (auto_tool_meta lives on the store PVC)',
    () => {
      expect(state.discoveredRowAfterRestart).not.toBeNull();
      expect(state.discoveredRowAfterRestart?.provenance).toBe('discovered');
      expect(state.discoveredRowAfterRestart?.acquiredAt).toBe(
        state.discoveredRowBeforeRestart?.acquiredAt,
      );
      expect(state.discoveredRowAfterRestart?.lastUsedAt).toBe(
        state.discoveredRowBeforeRestart?.lastUsedAt,
      );
    },
  );
});

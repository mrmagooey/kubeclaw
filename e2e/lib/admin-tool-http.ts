/**
 * Run an orchestrator admin tool IN the orchestrator process via the admin
 * HTTP server's `POST /tools` route.
 *
 * Why not `kubectl exec ... node -e "import('/app/dist/admin-shell.js')"`?
 * src/db.ts is sql.js -- fully in memory, saved by exporting the whole image
 * over the file. A second process exec'd into the pod loads its own copy;
 * its writes are overwritten by the orchestrator's next save (and a read
 * during that overwrite sees "database disk image is malformed"). Seven live
 * files used that pattern; their "registered X is absent" failures were this.
 *
 * Synchronous on purpose: every caller is synchronous. Uses curl.
 */
import { spawnSync } from 'node:child_process';
import {
  KUBECLAW_LIVE_ADMIN_LOCAL_PORT,
  KUBECLAW_LIVE_ADMIN_USERNAME,
} from '../minikube-live-setup.js';

const NAMESPACE = 'kubeclaw-live';
let cachedPassword: string | null = null;

function adminPassword(): string {
  if (cachedPassword !== null) return cachedPassword;
  const r = spawnSync(
    'kubectl',
    ['get', 'secret', '-n', NAMESPACE, 'kubeclaw-secrets', '-o', 'jsonpath={.data.admin-http-password}'],
    { encoding: 'utf8', stdio: 'pipe', timeout: 30_000 },
  );
  if (r.status !== 0 || !r.stdout) {
    throw new Error(`failed to read admin-http-password: ${r.stderr}`);
  }
  cachedPassword = Buffer.from(r.stdout, 'base64').toString('utf8');
  return cachedPassword;
}

/** curl exit codes for "could not reach the server" (7) / "connection dropped" (52/56). */
const CURL_CONN_FAILURES = new Set([7, 52, 56]);

export function runAdminToolHttp(
  toolName: string,
  input: Record<string, unknown>,
  opts: { timeout?: number } = {},
): { ok: boolean; stdout: string; stderr: string } {
  // The admin server is reached through a kubectl port-forward that dies
  // whenever the orchestrator pod is replaced (tests that `rollout restart`
  // it). The global setup's supervisor re-establishes it within seconds;
  // retry connection-level failures for up to a minute so callers see the
  // tool's answer, not the gap.
  const retryDeadline = Date.now() + 60_000;
  for (;;) {
    const r = runOnce(toolName, input, opts);
    if (!(r.connFailure && Date.now() < retryDeadline)) return r;
    spawnSync('sleep', ['2']);
  }
}

function runOnce(
  toolName: string,
  input: Record<string, unknown>,
  opts: { timeout?: number },
): { ok: boolean; stdout: string; stderr: string; connFailure?: boolean } {
  const r = spawnSync(
    'curl',
    [
      '-sS', '-o', '-', '-w', '\n%{http_code}',
      '-u', `${KUBECLAW_LIVE_ADMIN_USERNAME}:${adminPassword()}`,
      '-H', 'Content-Type: application/json',
      '--max-time', String(Math.ceil((opts.timeout ?? 60_000) / 1000)),
      '-X', 'POST', '--data-binary', '@-',
      `http://127.0.0.1:${KUBECLAW_LIVE_ADMIN_LOCAL_PORT}/tools`,
    ],
    {
      encoding: 'utf8',
      stdio: 'pipe',
      input: JSON.stringify({ name: toolName, input }),
      timeout: (opts.timeout ?? 60_000) + 5_000,
    },
  );
  if (r.status !== 0) {
    return {
      ok: false,
      stdout: r.stdout ?? '',
      stderr: `curl exited ${r.status}: ${r.stderr ?? ''}`,
      connFailure: r.status !== null && CURL_CONN_FAILURES.has(r.status),
    };
  }
  const out = r.stdout ?? '';
  const nl = out.lastIndexOf('\n');
  const code = Number(out.slice(nl + 1));
  const text = out.slice(0, nl);
  // executeTool reports tool-level failures as an "Error: ..." STRING with
  // status 200; callers already handle that. Non-200 here means the route
  // itself rejected the call.
  return { ok: code === 200, stdout: text + '\n', stderr: code === 200 ? '' : `HTTP ${code}: ${text}` };
}

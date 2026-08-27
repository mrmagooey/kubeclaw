/**
 * Shared `kubectl port-forward` helper.
 *
 * Extracted from the ~90 e2e test files that each hand-roll:
 *   spawn(kubectl port-forward) → poll until reachable → kill on teardown.
 *
 * Two forwarding shapes exist in the wild and are both supported here via
 * one option rather than two functions:
 *   - a single `kubectl port-forward` process, killed directly on teardown
 *     (most callers, e.g. e2e/lib/per-test-cluster.ts);
 *   - a `reconnect: true` bash `while true; do ...; done` wrapper that keeps
 *     re-establishing the forward if the target pod is replaced mid-test
 *     (used by tests that survive a rollout, e.g. help-slash-command.test.ts).
 */
import { spawn, spawnSync, type ChildProcess } from 'child_process';
import { createConnection } from 'net';

export interface PortForwardOpts {
  namespace: string;
  /** e.g. 'svc/kubeclaw-channel-http' or 'pod/kubeclaw-channel-http-abc123'. */
  target: string;
  localPort: number;
  remotePort: number;
  /** kubectl --context flag. Omit to use the current context. */
  context?: string;
  /**
   * Keep re-establishing the forward if the kubectl process dies (e.g. the
   * target pod is replaced by a rollout). Default false — a single process
   * that the caller is responsible for restarting if needed.
   */
  reconnect?: boolean;
  /** Seconds between reconnect attempts. Only used when reconnect=true. */
  reconnectDelaySec?: number;
  /**
   * Best-effort `fuser -k <port>/tcp` before forwarding, for callers that
   * previously did this to clear a leftover forward from a prior run.
   * Default false.
   */
  freePortFirst?: boolean;
  /**
   * Confirm the forward is actually accepting connections before resolving.
   * Defaults to a raw TCP connect to localPort. Pass a custom probe (e.g. an
   * authenticated fetch) when a plain connect isn't a meaningful readiness
   * signal for the target service.
   */
  probe?: () => Promise<boolean>;
  probeTimeoutMs?: number;
  probeIntervalMs?: number;
  /** Suppress the child process's stdio. Default true. */
  quiet?: boolean;
}

export interface PortForwardHandle {
  proc: ChildProcess;
  /** Kill the forward. Safe to call more than once. */
  stop(): void;
}

function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

/** Best-effort: kill anything already bound to `port`. Never throws. */
export function freePort(port: number): void {
  spawnSync('fuser', ['-k', `${port}/tcp`], { stdio: 'ignore' });
}

/**
 * Kill `proc` and everything under it. `proc` is always spawned detached
 * (its pid is also its process-group id), so signaling `-pid` reaches
 * grandchildren too — required for `reconnect: true`, where `proc` is a
 * `bash -c 'while true; do kubectl ...; done'` wrapper: a plain
 * `proc.kill()` only kills bash and orphans the running `kubectl`, which
 * keeps the local port bound. Never throws; safe to call after the process
 * has already exited.
 */
function killGroup(proc: ChildProcess): void {
  if (proc.pid == null) return;
  try {
    process.kill(-proc.pid, 'SIGTERM');
  } catch {
    // Usually ESRCH (group already gone). We don't discriminate on errno:
    // any failure to signal the group falls back to killing the direct
    // child. ponytail: on EPERM that would reap only the wrapper and leave
    // a grandchild running — same-uid children make this near-impossible
    // here; check err.code if that ever stops being true.
    try {
      proc.kill('SIGTERM');
    } catch {
      // Already exited — fine.
    }
  }
}

/** Poll a raw TCP connect to `port` until it succeeds or `timeoutMs` elapses. */
export async function waitForPortOpen(
  port: number,
  timeoutMs = 30_000,
  host = '127.0.0.1',
): Promise<void> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const ok = await new Promise<boolean>((resolve) => {
      const socket = createConnection({ host, port }, () => {
        socket.end();
        resolve(true);
      });
      socket.on('error', () => resolve(false));
      socket.setTimeout(2000, () => {
        socket.destroy();
        resolve(false);
      });
    });
    if (ok) return;
    await sleep(500);
  }
  throw new Error(
    `Port-forward to ${host}:${port} not ready after ${timeoutMs}ms`,
  );
}

/**
 * Start a `kubectl port-forward` to `opts.target` and wait until it's ready.
 * Caller MUST call the returned handle's `stop()` on teardown.
 */
export async function startPortForward(
  opts: PortForwardOpts,
): Promise<PortForwardHandle> {
  if (opts.freePortFirst) {
    freePort(opts.localPort);
    await sleep(1000);
  }

  const stdio = opts.quiet === false ? 'inherit' : 'ignore';
  let proc: ChildProcess;

  if (opts.reconnect) {
    const delaySec = opts.reconnectDelaySec ?? 0.1;
    const ctxFlag = opts.context ? `--context ${opts.context} ` : '';
    const cmd =
      `while true; do kubectl ${ctxFlag}--namespace ${opts.namespace} ` +
      `port-forward ${opts.target} ${opts.localPort}:${opts.remotePort} ` +
      `|| true; sleep ${delaySec}; done`;
    proc = spawn('bash', ['-c', cmd], {
      stdio: ['ignore', 'ignore', stdio === 'inherit' ? 'inherit' : 'ignore'],
      detached: true,
    });
  } else {
    const args = [
      ...(opts.context ? ['--context', opts.context] : []),
      '--namespace',
      opts.namespace,
      'port-forward',
      opts.target,
      `${opts.localPort}:${opts.remotePort}`,
    ];
    proc = spawn('kubectl', args, { stdio, detached: true });
  }

  let stopped = false;
  const stop = (): void => {
    if (stopped) return;
    stopped = true;
    killGroup(proc);
  };

  // Any failure past this point must kill `proc` before propagating —
  // otherwise the caller never gets the handle back and the port-forward
  // (or, in reconnect mode, the whole respawn loop) leaks past the test.
  try {
    const probeTimeoutMs = opts.probeTimeoutMs ?? 30_000;
    if (opts.probe) {
      const intervalMs = opts.probeIntervalMs ?? 1000;
      const deadline = Date.now() + probeTimeoutMs;
      let ready = false;
      while (Date.now() < deadline) {
        if (await opts.probe()) {
          ready = true;
          break;
        }
        await sleep(intervalMs);
      }
      if (!ready) {
        throw new Error(
          `Port-forward to localhost:${opts.localPort} not ready after ${probeTimeoutMs}ms`,
        );
      }
    } else {
      await waitForPortOpen(opts.localPort, probeTimeoutMs);
    }
  } catch (err) {
    stop();
    throw err;
  }

  return { proc, stop };
}

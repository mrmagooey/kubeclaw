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
  reclaimPort(port);
}

/**
 * Reclaim `port` from anything still holding it, including orphans left by a
 * PREVIOUS run that was killed before its teardown ran.
 *
 * `fuser -k` (what this used to be) is not enough on its own. With
 * `reconnect: true` the forward is a detached
 * `bash -c 'while true; do kubectl ...; done'` wrapper: kill the `kubectl` that
 * holds the socket and the wrapper respawns it within `reconnectDelaySec`, so
 * the port is never actually free and the eviction never converges. Measured on
 * a live host: FOUR orphaned wrappers plus two orphaned `kubectl` children all
 * fighting over port 14122, left by four runs killed mid-flight.
 *
 * Detached wrappers survive their parent by design (that is what makes the
 * forward outlive vitest's fork transitions), so a killed run always leaks one.
 * Startup must therefore be self-healing: kill the WRAPPERS first so nothing
 * respawns, then evict whoever still owns the socket, and verify.
 */
export function reclaimPort(port: number): void {
  // 1. Wrappers and their kubectl children, matched on this exact local port.
  //    The `[^0-9]` guard stops port 1412 from matching 14122.
  spawnSync('pkill', ['-f', `port-forward.*[^0-9]${port}:`], {
    stdio: 'ignore',
  });
  spawnSync('pkill', ['-f', `while true; do kubectl.*[^0-9]${port}:`], {
    stdio: 'ignore',
  });

  // 2. Whoever still owns the socket, by PID — all of them, not just the first.
  for (let attempt = 0; attempt < 5; attempt++) {
    const owners = spawnSync(
      'bash',
      [
        '-c',
        `ss -ltnp 2>/dev/null | grep ':${port} ' | grep -oE 'pid=[0-9]+' | cut -d= -f2 | sort -u`,
      ],
      { encoding: 'utf8' },
    );
    const pids = (owners.stdout || '')
      .split('\n')
      .map((l) => parseInt(l.trim(), 10))
      .filter((n) => Number.isInteger(n) && n > 0);
    if (pids.length === 0) return;
    for (const pid of pids) {
      try {
        process.kill(pid, 'SIGKILL');
      } catch {
        // Already gone.
      }
    }
    spawnSync('sleep', ['0.3']);
  }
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

function tryConnect(host: string, port: number): Promise<boolean> {
  return new Promise<boolean>((resolve) => {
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
}

/**
 * Poll a raw TCP connect to `port` until it succeeds or `timeoutMs` elapses.
 *
 * Tries BOTH 127.0.0.1 and ::1 unless an explicit host is given. This host is
 * dual-stack and `localhost` resolves to ::1: an IPv4-only probe can therefore
 * poll a working forward forever and then fail with the misleading
 * "Port-forward to 127.0.0.1:<port> not ready after 90000ms" -- which is
 * exactly what e2e/search-slash-command.test.ts hit at 90s in a bounded run,
 * and what made e2e/compact-summary.test.ts FAIL SOLO after being migrated
 * onto this helper, when its own probe (an HTTP fetch against `localhost`,
 * i.e. resolver-driven) had been passing.
 *
 * A readiness probe must not be narrower than the thing it is probing.
 */
export async function waitForPortOpen(
  port: number,
  timeoutMs = 30_000,
  host?: string,
): Promise<void> {
  const hosts = host ? [host] : ['127.0.0.1', '::1'];
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    for (const h of hosts) {
      if (await tryConnect(h, port)) return;
    }
    await sleep(500);
  }
  throw new Error(
    `Port-forward to ${hosts.join('/')}:${port} not ready after ${timeoutMs}ms`,
  );
}

/**
 * Start a `kubectl port-forward` to `opts.target` and wait until it's ready.
 * Caller MUST call the returned handle's `stop()` on teardown.
 */
export async function startPortForward(
  opts: PortForwardOpts,
): Promise<PortForwardHandle> {
  // Always reclaim, not just when the caller opts in. Orphans from a killed
  // run are not the caller's fault and affect every caller equally: whoever
  // forwards this port next inherits a wrapper that keeps stealing it back.
  // Scoped to this one local port, and ports are unique per test file, so this
  // cannot disturb a concurrently-running file.
  reclaimPort(opts.localPort);
  if (opts.freePortFirst) {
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
    // 90s, not 30s. Under the bounded phase's concurrent installs the node is
    // scheduling ~18 pods at once and a forward's target legitimately takes
    // longer to accept connections. Measured: the same four files
    // (credential-injection{,-istio}, per-group-capability-scale-down,
    // rate-limit-status) ALL failed at 6 workers and ALL passed at 3 — pure
    // contention, not logic.
    //
    // Widening the budget rather than lowering concurrency is the better trade:
    // the waiting overlaps across workers, so wall time barely moves, whereas
    // halving the workers roughly doubles it. A genuinely dead forward still
    // fails, just later.
    const probeTimeoutMs = opts.probeTimeoutMs ?? 90_000;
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

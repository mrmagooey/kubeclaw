/**
 * Global setup for the minikube-live suite.
 *
 * Stands up a fully helm-deployed kubeclaw release in minikube, pointed at the
 * real LLM provider at LIVE_LLM_BASE_URL. Runs in its own namespace
 * (`kubeclaw-live`) so it does not collide with any existing `kubeclaw`
 * install used by the regular e2e suite.
 *
 * Provider config (override via env vars):
 *   LIVE_LLM_BASE_URL   http://localhost:11434/v1  (default — set to override)
 *   LIVE_LLM_MODEL      gemma-4-E4B-it-Q4_0.gguf
 *   LIVE_LLM_API_KEY    no-key
 *
 * Channel pod auth (the deployed HTTP channel uses Basic auth):
 *   USER  = alice
 *   PASS  = livepass
 *
 * Test driver port-forwards svc/kubeclaw-channel-e2e-http →
 * localhost:KUBECLAW_LIVE_HTTP_LOCAL_PORT (installed in global setup).
 */
import { spawn, spawnSync, type ChildProcess } from 'child_process';
import { readdirSync, statSync } from 'fs';
import { join } from 'path';
import { LIVE_BASE_URL, LIVE_MODEL, LIVE_API_KEY } from './lib/live-llm.js';
import { reclaimPort } from './lib/port-forward.js';
import {
  startMockLLMServer,
  stopMockLLMServer,
} from './lib/mock-llm-server.js';
import { runAdminToolHttp } from './lib/admin-tool-http.js';

const NAMESPACE = 'kubeclaw-live';
const RELEASE = 'kubeclaw-live';
const CHART_DIR = './helm/kubeclaw';

// The echo and http channel images this repo does not build from source —
// their Dockerfiles live in kubeclaw-channel-template (echo) and
// kubeclaw-channel-http (http), sibling repos of this one. Same env vars as
// e2e/global-setup.ts's equivalent consts. Overridable so CI (or a
// developer) can point at a real published tag once one exists.
export const ECHO_IMAGE =
  process.env.KUBECLAW_E2E_CHANNEL_ECHO_IMAGE ?? 'kubeclaw-channel-echo:latest';
export const HTTP_IMAGE =
  process.env.KUBECLAW_E2E_CHANNEL_HTTP_IMAGE ?? 'kubeclaw-channel-http:latest';

/**
 * Ensure a channel image this repo cannot build from source (unlike the
 * kubeclaw-test-* fixtures above, which ensureImage() builds from a local
 * Dockerfile) exists in minikube's Docker daemon. If already present, skip.
 * If not, and a checkout path is given via env, build from it. Otherwise,
 * warn and let the e2e files that need it fail with an actionable message
 * instead of a mysterious ImagePullBackOff.
 */
function ensureExternalChannelImage(image: string, checkoutEnv: string, label: string): void {
  console.log(`🐳 Checking for ${image} in minikube docker daemon...`);
  const check = spawnSync(
    'bash',
    ['-c', `eval $(minikube docker-env) && docker image inspect ${image} -f "{{.Id}}" 2>/dev/null`],
    { encoding: 'utf8' },
  );
  if (check.status === 0 && check.stdout.trim()) {
    console.log(`✅ ${image} already present\n`);
    return;
  }
  const checkout = process.env[checkoutEnv];
  if (!checkout) {
    console.warn(
      `⚠️  ${image} not found in minikube and ${checkoutEnv} is unset — ` +
      `e2e files needing the ${label} channel will fail with ImagePullBackOff. ` +
      `Set ${checkoutEnv}=/path/to/kubeclaw-channel-${label} to build it here, ` +
      `or pre-build/pre-pull the image before running e2e.\n`,
    );
    return;
  }
  console.log(`🔨 Building ${image} from ${checkout} inside minikube docker daemon...`);
  const build = spawnSync(
    'bash',
    ['-c', `eval $(minikube docker-env) && docker build -t ${image} ${checkout}`],
    { encoding: 'utf8', stdio: 'inherit', timeout: 120_000 },
  );
  if (build.status !== 0) {
    throw new Error(`${label} channel image build failed (exit ${build.status})`);
  }
  console.log(`✅ ${image} built\n`);
}

// ── KUBECLAW_LIVE_MOCK=1 ────────────────────────────────────────────────────
// Opt-in, default OFF. When set, globalSetup:
//   1. installs the http channel DECLARATIVELY (helm `channels.*` values)
//      instead of calling the admin install_channel tool, and
//   2. points the deployed release at the e2e mock LLM server (already used
//      by the whole regular e2e suite — e2e/lib/mock-llm-server.ts) instead
//      of a real provider.
// installHttpChannel() itself has no LLM in the loop (install_channel is a
// direct tool call), so (2) is the only thing MOCK_MODE still buys the REST
// e2e suite files that make only K8s/DB assertions — (1) exists to also
// exercise the declarative Helm install path distinctly from install_channel.
const MOCK_MODE = process.env.KUBECLAW_LIVE_MOCK === '1';
// Dedicated port, distinct from the regular e2e suite's shared mock server
// (11434) and every other port this file reserves — no reason to contend
// for the same OS-level lock/refcount file as an unrelated suite.
const MOCK_LLM_PORT = 18985;
let mockLlmStarted = false;

/**
 * The mock LLM runs as a plain Node http.Server on the TEST HOST, not
 * in-cluster — so a channel pod can't reach it via localhost or a
 * kubectl port-forward (those only forward host→cluster, not the reverse).
 *
 * minikube (docker driver) already solves exactly this: every node has a
 * `host.minikube.internal` entry in its own /etc/hosts resolving to the
 * docker network's gateway IP — the address at which node-namespace (and,
 * verified empirically against this cluster's Cilium CNI, POD-namespace)
 * traffic reaches the host. Cluster DNS (CoreDNS) does NOT know this name
 * (only the node's own /etc/hosts does), so pods must be given the raw IP.
 *
 * Reads it once via `minikube ssh` rather than hardcoding the docker
 * driver's usual 192.168.49.1 — the docker network's subnet is not
 * guaranteed stable across hosts/minikube versions, but this hostname
 * always resolves correctly on the node itself.
 */
function getMinikubeHostGatewayIp(): string {
  const r = run('minikube', ['ssh', '--', 'getent hosts host.minikube.internal'], {
    allowFail: true,
  });
  const ip = r.stdout.trim().split(/\s+/)[0];
  if (!r.ok || !ip) {
    throw new Error(
      `failed to resolve host.minikube.internal from inside the minikube node ` +
        `(needed to reach the mock LLM server running on the test host):\n${r.stderr}`,
    );
  }
  return ip;
}

export const KUBECLAW_LIVE_HTTP_LOCAL_PORT = 14081;
export const KUBECLAW_LIVE_REDIS_LOCAL_PORT = 16381;
// Primary user (kept for backward compatibility with existing test files).
export const KUBECLAW_LIVE_USER = 'alice';
export const KUBECLAW_LIVE_PASS = 'livepass';
// Named aliases used by the multi-user isolation suite.
export const KUBECLAW_LIVE_USER_A = 'alice';
export const KUBECLAW_LIVE_PASS_A = 'livepass';
export const KUBECLAW_LIVE_USER_B = 'bob';
export const KUBECLAW_LIVE_PASS_B = 'bobpass';

// ── oauth-webchat channel constants ──────────────────────────────────────────
// Port 14082 — non-clashing with HTTP (14081) and Redis (16381).
// The test user alice@test.local is hardcoded in the test-oauth-provider fixture.
export const KUBECLAW_LIVE_OAUTH_WEBCHAT_LOCAL_PORT = 14082;

// ── admin shell constants ─────────────────────────────────────────────────────
// Port 14083 — next free after oauth-webchat (14082).
// The orchestrator's admin sidecar listens on port 9090 cluster-internal.
// The admin password is auto-generated by the chart and stored in kubeclaw-secrets.
export const KUBECLAW_LIVE_ADMIN_LOCAL_PORT = 14083;
export const KUBECLAW_LIVE_ADMIN_USERNAME = 'admin';
// Initialised inside setup() by reading the chart-managed Secret.
export let KUBECLAW_LIVE_ADMIN_PASS = '';
// Port 18090 — local port-forward for the in-cluster test OIDC provider.
// Tests use this to follow the authorize redirect from the host.
export const KUBECLAW_LIVE_TEST_OAUTH_LOCAL_PORT = 18090;

/**
 * Every local port this suite forwards. Reclaimed before globalSetup spawns
 * any forward.
 *
 * Why this is needed: these forwards are detached `bash -c 'while true; do
 * kubectl ...; done'` wrappers, so they SURVIVE a killed run by design -- that
 * is what makes them outlive vitest's fork transitions. A run that dies before
 * teardown therefore always leaks one, and the next run cannot bind the port.
 * Observed exactly that: `channel-manifest-registry` executed 0/0 tests because
 * an orphaned kubectl still held :14083
 * ("bind: address already in use" x6, globalSetup never completed).
 *
 * `reclaimPort` (e2e/lib/port-forward.ts) kills the WRAPPERS first -- killing
 * only the kubectl lets the wrapper respawn it within its sleep interval, so
 * eviction never converges -- then evicts whoever still owns the socket by PID.
 */
const KUBECLAW_LIVE_ALL_LOCAL_PORTS = [
  KUBECLAW_LIVE_HTTP_LOCAL_PORT,
  KUBECLAW_LIVE_REDIS_LOCAL_PORT,
  KUBECLAW_LIVE_OAUTH_WEBCHAT_LOCAL_PORT,
  KUBECLAW_LIVE_ADMIN_LOCAL_PORT,
  KUBECLAW_LIVE_TEST_OAUTH_LOCAL_PORT,
];

function reclaimAllLivePorts(): void {
  for (const port of KUBECLAW_LIVE_ALL_LOCAL_PORTS) reclaimPort(port);
}
export const KUBECLAW_LIVE_OAUTH_WEBCHAT_USER = 'alice@test.local';
// Cookie secret must be ≥32 chars (enforced by parseConfig).
export const KUBECLAW_LIVE_OAUTH_WEBCHAT_COOKIE_SECRET =
  'kubeclaw-live-e2e-oauth-cookie-secret-32bytes!';

// Read from a Secret at runtime (initialised inside setup()).
export let KUBECLAW_LIVE_REDIS_URL = '';

let portForwardProcess: ChildProcess | null = null;
let redisPortForwardProcess: ChildProcess | null = null;
let oauthWebchatPortForwardProcess: ChildProcess | null = null;
let testOauthPortForwardProcess: ChildProcess | null = null;
let adminPortForwardProcess: ChildProcess | null = null;

function sleep(ms: number) {
  return new Promise<void>((r) => setTimeout(r, ms));
}

function run(
  cmd: string,
  args: string[],
  opts: { timeout?: number; allowFail?: boolean } = {},
): { ok: boolean; stdout: string; stderr: string } {
  const result = spawnSync(cmd, args, {
    encoding: 'utf8',
    stdio: 'pipe',
    timeout: opts.timeout ?? 60_000,
  });
  if (result.status !== 0 && !opts.allowFail) {
    throw new Error(
      `[${cmd} ${args.join(' ')}] exit ${result.status}\nstderr: ${result.stderr}\nstdout: ${result.stdout}`,
    );
  }
  return {
    ok: result.status === 0,
    stdout: result.stdout ?? '',
    stderr: result.stderr ?? '',
  };
}

// CNI required for NetworkPolicy enforcement. The live suite's
// minikube-live-network-policy tests assume Cilium (or another enforcing CNI)
// is installed; minikube's default bridge CNI silently ignores
// NetworkPolicies, which lets policy regressions ship without a test signal.
const REQUIRED_CNI = 'cilium';

function isEnforcingCniReady(): boolean {
  // Detect by checking for a Cilium DaemonSet in kube-system.
  const r = spawnSync(
    'kubectl',
    [
      'get',
      'daemonset',
      'cilium',
      '-n',
      'kube-system',
      '-o',
      'jsonpath={.status.numberReady}',
    ],
    { encoding: 'utf8' },
  );
  if (r.status !== 0) return false;
  const ready = parseInt(r.stdout.trim() || '0', 10);
  return ready > 0;
}

async function ensureMinikube(): Promise<void> {
  const which = run('which', ['minikube'], { allowFail: true });
  if (!which.ok) {
    throw new Error(
      'minikube is not installed and the live suite requires it for CNI control.',
    );
  }

  // Probe current minikube status. If running with the wrong CNI, recreate.
  const status = run('minikube', ['status', '--format={{.Host}}'], {
    allowFail: true,
  });
  const isRunning = status.ok && status.stdout.trim() === 'Running';

  if (isRunning && isEnforcingCniReady()) {
    console.log(`✅ minikube running with ${REQUIRED_CNI} CNI`);
    return;
  }

  if (isRunning) {
    console.log(
      `⚠️  minikube is running but ${REQUIRED_CNI} DaemonSet is not present — ` +
        'recreating cluster so NetworkPolicy enforcement is active.',
    );
    const del = run('minikube', ['delete'], {
      timeout: 120_000,
      allowFail: true,
    });
    if (!del.ok) {
      console.warn(
        '⚠️  minikube delete reported non-zero; continuing to start anyway.',
      );
    }
  }

  console.log(`🚀 Starting minikube with --cni=${REQUIRED_CNI}...`);
  // 8 GB / 4 CPU — the live-suite now installs ~6 capabilities at runtime
  // across the test files; under 4 GB/2 CPU the orchestrator's task-request
  // queue backs up and downstream test beforeAlls time out waiting for
  // Deployments.
  const start = run(
    'minikube',
    [
      'start',
      '--driver=docker',
      // Sizing is overridable: on a 12-core / 61 GiB host the 4/8192 default
      // ran the suite at ~5.8 GiB used and 70-80 min per full run.
      `--memory=${process.env.KUBECLAW_LIVE_MINIKUBE_MEMORY ?? '8192'}`,
      `--cpus=${process.env.KUBECLAW_LIVE_MINIKUBE_CPUS ?? '4'}`,
      `--cni=${REQUIRED_CNI}`,
      '--wait=all',
    ],
    { timeout: 600_000 },
  );
  if (!start.ok) {
    throw new Error('minikube start failed');
  }
  run('kubectl', ['config', 'use-context', 'minikube']);
  run('kubectl', ['cluster-info']);

  console.log(`⏳ Waiting for ${REQUIRED_CNI} DaemonSet to be ready...`);
  const cniDeadline = Date.now() + 180_000;
  while (Date.now() < cniDeadline) {
    if (isEnforcingCniReady()) {
      console.log(`✅ ${REQUIRED_CNI} ready`);
      return;
    }
    await new Promise((r) => setTimeout(r, 3000));
  }
  throw new Error(`${REQUIRED_CNI} DaemonSet did not become Ready within 180s`);
}

/**
 * Idempotently install Istio (minimal profile, low-resource proxies).
 * Skips if the virtualservices CRD is already present.
 *
 * NOTE: Cilium + Istio coexistence at 8GB is validated separately by the
 * coordinator; this install is idempotent.
 */
async function ensureIstio(): Promise<void> {
  // Check for idempotency sentinel — skip if already installed.
  const crdCheck = run(
    'kubectl',
    ['get', 'crd', 'virtualservices.networking.istio.io'],
    { allowFail: true },
  );
  if (crdCheck.ok) {
    console.log(
      '✅ Istio already installed (virtualservices CRD present) — skipping',
    );
    return;
  }

  // Locate istioctl — prefer PATH, fall back to ~/istio-1.30.2/bin/istioctl.
  // ponytail: same version pin as setup/minikube.ts; keep them in sync when
  // bumping (Istio's k8s support matrix moves faster than this pin does).
  const ISTIO_VERSION = '1.30.2';
  const homeDir = process.env.HOME ?? '/root';
  const downloadedPath = `${homeDir}/istio-${ISTIO_VERSION}/bin/istioctl`;

  const whichIstio = run('which', ['istioctl'], { allowFail: true });
  let istioctlBin = whichIstio.ok ? 'istioctl' : downloadedPath;

  // Check downloaded path exists.
  const binExists = run('test', ['-f', downloadedPath], { allowFail: true });
  if (!whichIstio.ok && !binExists.ok) {
    console.log(`🔽 Downloading istioctl ${ISTIO_VERSION}...`);
    run(
      'bash',
      [
        '-c',
        `curl -L https://istio.io/downloadIstio | ISTIO_VERSION=${ISTIO_VERSION} sh -`,
      ],
      { timeout: 300_000 },
    );
    istioctlBin = downloadedPath;
  }

  console.log(`🔧 Installing Istio ${ISTIO_VERSION} (minimal profile)...`);
  run(
    istioctlBin,
    [
      'install',
      '--set',
      'profile=minimal',
      '--set',
      'values.global.proxy.resources.requests.cpu=10m',
      '--set',
      'values.global.proxy.resources.requests.memory=40Mi',
      '-y',
    ],
    { timeout: 300_000 },
  );

  console.log('⏳ Waiting for Istio pods to be Ready (up to 5 min)...');
  run(
    'kubectl',
    [
      'wait',
      '--for=condition=Ready',
      'pods',
      '--all',
      '-n',
      'istio-system',
      '--timeout=300s',
    ],
    { timeout: 360_000 },
  );
  console.log('✅ Istio ready\n');
}

function latestMtimeUnder(
  dir: string,
  exclude: Set<string> = new Set(['node_modules', '.git', '.claude', 'dist']),
): number {
  let latest = 0;
  const stack: string[] = [dir];
  while (stack.length) {
    const cur = stack.pop()!;
    let entries: string[];
    try {
      entries = readdirSync(cur);
    } catch {
      continue;
    }
    for (const name of entries) {
      if (exclude.has(name)) continue;
      const p = join(cur, name);
      let st;
      try {
        st = statSync(p);
      } catch {
        continue;
      }
      if (st.isDirectory()) stack.push(p);
      else if (st.mtimeMs > latest) latest = st.mtimeMs;
    }
  }
  return latest;
}

async function ensureImage(
  imageName: string,
  dockerfile: string,
  contextDir: string = '.',
  requiredFiles: string[] = [],
  sourceDirs: string[] = [],
): Promise<void> {
  console.log(`🐳 Checking for ${imageName} in minikube docker daemon...`);
  const check = spawnSync(
    'bash',
    [
      '-c',
      `eval $(minikube docker-env) && docker image inspect ${imageName} -f "{{.Id}}|{{.Created}}" 2>/dev/null`,
    ],
    { encoding: 'utf8' },
  );

  let needsBuild = !(check.status === 0 && check.stdout.trim());

  // Compare image creation time against the latest mtime under sourceDirs.
  // If any source file is newer, the image is stale and must be rebuilt.
  if (!needsBuild && sourceDirs.length > 0) {
    const created = check.stdout.split('|')[1]?.trim();
    const imageCreatedMs = created ? Date.parse(created) : NaN;
    if (Number.isFinite(imageCreatedMs)) {
      let latest = 0;
      for (const d of sourceDirs) {
        const m = latestMtimeUnder(d);
        if (m > latest) latest = m;
      }
      if (latest > imageCreatedMs) {
        console.log(
          `⚠️  ${imageName} is older than source files in ${sourceDirs.join(', ')} — rebuilding...`,
        );
        needsBuild = true;
      }
    }
  }

  // Even if the image exists, verify required files are present.
  // A stale image built from the wrong Dockerfile may be missing expected
  // artefacts (e.g. tool-server.js) causing tool pods to crash with
  // MODULE_NOT_FOUND at runtime.
  if (!needsBuild && requiredFiles.length > 0) {
    for (const f of requiredFiles) {
      const verify = spawnSync(
        'bash',
        [
          '-c',
          `eval $(minikube docker-env) && docker run --rm --entrypoint="" ${imageName} test -f ${f} 2>/dev/null`,
        ],
        { encoding: 'utf8' },
      );
      if (verify.status !== 0) {
        console.log(
          `⚠️  ${imageName} exists but is missing ${f} — rebuilding...`,
        );
        needsBuild = true;
        break;
      }
    }
  }

  if (!needsBuild) {
    console.log(`✅ ${imageName} already present\n`);
    return;
  }

  console.log(`🔨 Building ${imageName} inside minikube docker daemon...`);
  const build = spawnSync(
    'bash',
    [
      '-c',
      `eval $(minikube docker-env) && docker build -t ${imageName} -f ${dockerfile} ${contextDir}`,
    ],
    { encoding: 'utf8', stdio: 'inherit', timeout: 900_000 },
  );
  if (build.status !== 0) {
    throw new Error(`${imageName} build failed (exit ${build.status})`);
  }
  console.log(`✅ ${imageName} built\n`);
}

function waitForPod(labelSelector: string, timeoutMs: number): Promise<void> {
  return new Promise(async (resolve, reject) => {
    const deadline = Date.now() + timeoutMs;
    while (Date.now() < deadline) {
      const res = run(
        'kubectl',
        [
          'get',
          'pods',
          '-n',
          NAMESPACE,
          '-l',
          labelSelector,
          '-o',
          'jsonpath={.items[*].status.conditions[?(@.type=="Ready")].status}',
        ],
        { allowFail: true },
      );
      if (
        res.ok &&
        res.stdout
          .trim()
          .split(/\s+/)
          .every((s) => s === 'True')
      ) {
        return resolve();
      }
      await sleep(3000);
    }
    // Dump pod state for debugging
    const dump = run(
      'kubectl',
      ['get', 'pods', '-n', NAMESPACE, '-l', labelSelector, '-o', 'wide'],
      { allowFail: true },
    );
    reject(
      new Error(
        `pods matching ${labelSelector} not Ready within ${timeoutMs}ms\n${dump.stdout}\n${dump.stderr}`,
      ),
    );
  });
}

/**
 * Given the raw stdout of `kubectl get pvc -n <ns> -o json`, return the names
 * of PVCs that are in Terminating state (i.e. have a non-empty deletionTimestamp).
 *
 * This is a pure, side-effect-free function exported for unit testing.
 * Returns [] on any parse error — never throws.
 */
export function stuckTerminatingPvcNames(pvcListJson: string): string[] {
  try {
    if (!pvcListJson || !pvcListJson.trim()) return [];
    const list = JSON.parse(pvcListJson) as {
      items?: Array<{
        metadata?: { name?: string; deletionTimestamp?: string | null };
      }>;
    };
    if (!Array.isArray(list?.items)) return [];
    const names: string[] = [];
    for (const item of list.items) {
      const ts = item?.metadata?.deletionTimestamp;
      if (ts != null && ts !== '') {
        const name = item?.metadata?.name;
        if (name) names.push(name);
      }
    }
    return names;
  } catch {
    return [];
  }
}

/**
 * Pre-install guard: forcibly remove any PVCs in the Terminating state before
 * helm upgrade --install runs.
 *
 * WHY THIS IS NEEDED:
 * When a prior run left the namespace behind (e.g. KUBECLAW_LIVE_KEEP=1, or a
 * teardown that only ran `helm uninstall` without waiting for PVC deletion), its
 * PVCs can remain in Terminating state — the `kubernetes.io/pvc-protection`
 * finalizer prevents deletion until all pods using the PVC are gone. The next
 * run's helm install creates pods that attempt to bind those same-named PVCs,
 * and the scheduler reports:
 *   "0/1 nodes are available: persistentvolumeclaim "kubeclaw-channel-http-sessions"
 *    is being deleted. not found"
 * → the channel-http pod stays Pending forever → globalSetup readiness wait
 * times out (240 s) → the whole suite aborts before a single test runs.
 *
 * Fix: strip the protection finalizer from each stuck PVC so Kubernetes can
 * complete the deletion, then wait (up to 30 s per PVC) for them to disappear.
 * No-op on a clean namespace or if the namespace does not exist yet.
 */
function clearStuckPvcs(): void {
  // List PVCs; if namespace absent or any error, there is nothing to do.
  const result = run('kubectl', ['get', 'pvc', '-n', NAMESPACE, '-o', 'json'], {
    allowFail: true,
  });
  if (!result.ok) return;

  const stuck = stuckTerminatingPvcNames(result.stdout);
  if (stuck.length === 0) return;

  console.log(
    `🧹 Clearing ${stuck.length} stuck Terminating PVC(s): ${stuck.join(', ')}`,
  );

  for (const name of stuck) {
    // Strip the kubernetes.io/pvc-protection finalizer so the API server can
    // complete the delete. allowFail: the PVC may disappear between list and patch.
    run(
      'kubectl',
      [
        'patch',
        '-n',
        NAMESPACE,
        'pvc',
        name,
        '-p',
        '{"metadata":{"finalizers":null}}',
        '--type=merge',
      ],
      { allowFail: true },
    );
  }

  // Wait for each PVC to actually disappear (up to 30 s each).
  for (const name of stuck) {
    run(
      'kubectl',
      ['wait', '--for=delete', `pvc/${name}`, '-n', NAMESPACE, '--timeout=30s'],
      { allowFail: true, timeout: 35_000 },
    );
    console.log(`🧹   PVC ${name} deleted`);
  }
}

async function helmInstall(llm: {
  baseUrl: string;
  model: string;
  apiKey: string;
}): Promise<void> {
  // Wait for any in-flight deletion of our namespace to COMPLETE before
  // installing. Back-to-back runs race here: the previous file's teardown
  // issues `kubectl delete namespace` and returns, but termination is
  // asynchronous, and helm then fails with
  //   secrets "sh.helm.release.v1.kubeclaw-live.v1" is forbidden: unable to
  //   create new content in namespace kubeclaw-live because it is being terminated
  // which surfaces as `Executed 0/0 tests` -- a run that looks clean because
  // it never ran anything.
  const nsDeadline = Date.now() + 180_000;
  for (;;) {
    const phase = run(
      'kubectl',
      ['get', 'namespace', NAMESPACE, '-o', 'jsonpath={.status.phase}'],
      { allowFail: true },
    );
    if (!phase.ok || phase.stdout.trim() !== 'Terminating') break;
    if (Date.now() > nsDeadline) {
      throw new Error(
        `namespace ${NAMESPACE} stuck Terminating for 180s -- refusing to install over it`,
      );
    }
    console.log(`⏳ namespace ${NAMESPACE} still Terminating, waiting...`);
    await sleep(3000);
  }

  // Guard: remove any Terminating PVCs from a prior run before helm creates pods
  // that would try to bind them (which would leave those pods Pending forever).
  clearStuckPvcs();

  // Pre-create the namespace with Helm ownership metadata.
  run('kubectl', ['create', 'namespace', NAMESPACE], { allowFail: true });
  run('kubectl', [
    'label',
    'namespace',
    NAMESPACE,
    'app.kubernetes.io/managed-by=Helm',
    '--overwrite',
  ]);
  run('kubectl', [
    'annotate',
    'namespace',
    NAMESPACE,
    `meta.helm.sh/release-name=${RELEASE}`,
    `meta.helm.sh/release-namespace=${NAMESPACE}`,
    '--overwrite',
  ]);

  // MOCK_MODE: pre-create the http channel's credentials Secret before helm
  // creates the Deployment — the declarative channel-pods.yaml template
  // references it via a required (non-optional) secretKeyRef, so a missing
  // Secret would leave the pod stuck in CreateContainerConfigError.
  if (MOCK_MODE) {
    run(
      'kubectl',
      [
        'create',
        'secret',
        'generic',
        `kubeclaw-channel-${HTTP_INSTANCE}`,
        '-n',
        NAMESPACE,
        `--from-literal=users=${HTTP_INSTANCE_USERS}`,
      ],
      { allowFail: true },
    );
  }

  console.log(
    `📦 helm install ${RELEASE} → ${NAMESPACE} (LLM=${llm.baseUrl}, model=${llm.model}, mock=${MOCK_MODE})...`,
  );
  const setArgs = [
    'upgrade',
    '--install',
    RELEASE,
    CHART_DIR,
    '--namespace',
    NAMESPACE,
    '-f',
    './helm/kubeclaw/values-minikube.yaml',
    '--timeout',
    '180s',
    '--set',
    `namespace=${NAMESPACE}`,
    '--set',
    `secrets.anthropicApiKey=test-key`,
    '--set',
    `secrets.openaiApiKey=${llm.apiKey}`,
    '--set-string',
    `secrets.openaiBaseUrl=${llm.baseUrl}`,
    '--set-string',
    `secrets.directLlmModel=${llm.model}`,
    '--set',
    `credentialInjection.mode=off`,
    // The agent-runner aborts a bootstrap at 20 tool rounds by default. The
    // telegram skill (npm ci, write channel-entry.js, validate it, ask for a
    // token, validate the token, hash, commit) exhausts that before reaching
    // commit_channel_config -- captured live:
    // "Max tool rounds (20) reached in bootstrap, aborting".
    '--set',
    'maxToolRounds=40',
    // Production default is 300 s. The channel-upgrade file has to watch the
    // old PVC actually get deleted; 30 s keeps that a real measurement without
    // a five-minute wait per run.
    '--set',
    'upgradeOldPvcGraceSeconds=30',
    // 8080 = local LLM endpoint, 6333 = Qdrant (RAG), 6667 = test IRC daemon,
    // 3000 = MCP capability pods (channel→capability for tools tests).
    // MOCK_LLM_PORT is appended in MOCK_MODE so channel/agent pods can reach
    // the host-side mock LLM server at host.minikube.internal:MOCK_LLM_PORT.
    '--set',
    `networkPolicy.extraEgressPorts={8080,6333,6667,3000${MOCK_MODE ? `,${MOCK_LLM_PORT}` : ''}}`,
    ...(MOCK_MODE
      ? [
          // Declarative install (docs/INSTALLING_A_CHANNEL.md "(b) Declarative
          // Helm") in place of the admin install_channel tool call. Same
          // instance name as the install_channel path (HTTP_INSTANCE) so the
          // resulting Deployment/Service (kubeclaw-channel-e2e-http) and its
          // label (app=kubeclaw-channel-e2e-http) are unchanged — every test
          // file that references them keeps working unmodified. The `http`
          // channelManifest (image + httpPort) is already declared above via
          // `channelManifests.http.*`, so the channel container renders with
          // a valid image straight from that entry.
          '--set',
          `channels.${HTTP_INSTANCE}.enabled=true`,
          '--set',
          `channels.${HTTP_INSTANCE}.type=http`,
          '--set',
          `channels.${HTTP_INSTANCE}.httpPort=4080`,
          '--set',
          `channels.${HTTP_INSTANCE}.envVars[0].name=HTTP_CHANNEL_USERS`,
          '--set',
          `channels.${HTTP_INSTANCE}.envVars[0].key=users`,
        ]
      : []),
    // Note: the test MCP capability is installed at RUNTIME from the test
    // file (via Redis IPC), not at helm time — this avoids a startup-time race
    // where the orchestrator publishes capabilities_update before the channel
    // pod has subscribed to its control channel.
    // Declare `capabilities:` values so the orchestrator's CAPABILITIES_VALUES
    // startup ingestion (src/index.ts) deploys these as real cluster-scoped
    // capabilities via the reconciler — the static capability-pods.yaml
    // template that used to render them directly is gone (single-owner
    // migration). `kind=http` is required: a spec with no recognized `kind`
    // fails buildYaml() and the fixture never gets deployed at all. Names are
    // `kubeclaw-cap-<name>` (deploymentName(), not the old kubeclaw-capability-
    // prefix). Deploy our test embedding server at kubeclaw-cap-test-embed:8080
    // — channel pods reach it by name.
    '--set',
    'capabilities.test-embed.kind=http',
    '--set',
    'capabilities.test-embed.image=kubeclaw-test-embedding:latest',
    '--set',
    'capabilities.test-embed.port=8080',
    // Point the embedding client (in channel pod) at the test embedding
    // server. Also override embedding dim to match the fixture (1536).
    '--set-string',
    `secrets.embeddingBaseUrl=http://kubeclaw-cap-test-embed:8080/v1`,
    '--set',
    'secrets.embeddingDim=1536',
    // Deploy the test IRC daemon as a capability pod, named
    // kubeclaw-cap-test-ircd by the orchestrator reconciler. Port 6667 is
    // the IRC port; with no probe/healthPath set, the reconciler defaults a
    // bare `kind=http` spec to a tcpSocket readiness/liveness probe. The
    // HTTP side-channel (8080) is only reached via kubectl exec from tests.
    '--set',
    'capabilities.test-ircd.kind=http',
    '--set',
    'capabilities.test-ircd.image=kubeclaw-test-ircd:latest',
    '--set',
    'capabilities.test-ircd.port=6667',
    // Deploy the test OIDC provider as a capability pod. It serves the
    // OpenID Connect Authorization Code flow for the oauth-webchat channel.
    // Port 8080 is already allowed by extraEgressPorts — no additional
    // network-policy change needed. The test user is alice@test.local.
    '--set',
    'capabilities.test-oauth.kind=http',
    '--set',
    'capabilities.test-oauth.image=kubeclaw-test-oauth:latest',
    '--set',
    'capabilities.test-oauth.port=8080',
    // Register the Researcher specialist so @Researcher mentions are dispatched
    // to the specialist runner. The default chart values.yaml has specialists:[]
    // (empty); we inject it here so the minikube-live suite gets the specialist
    // without requiring changes to the chart defaults.
    // Used by e2e/minikube-live-researcher.test.ts.
    '--set-json',
    'specialists=[{"name":"Researcher","prompt":"You are a web-research specialist. When given a topic or question:\\n1. Search for relevant, current information using available search tools.\\n2. Fetch and read promising sources to gather details.\\n3. Synthesise findings into a concise, structured summary with:\\n   - A one-paragraph executive summary.\\n   - Key facts as a bulleted list.\\n   - Source URLs cited inline.\\nStay factual; note when information is uncertain or conflicting.\\n","triggers":["researcher"],"llmProvider":"openrouter","tools":["web_search","web_fetch"]}]',
    // Register the "http" channel type against the real kubeclaw-channel-http
    // image (sub-plan D) — replaces the temporary fixture built FROM
    // kubeclaw-orchestrator:latest that sub-plan A Task 10 used before that
    // image existed. installHttpChannel() below deploys it as instance
    // "e2e-http" via the admin install_channel tool for the REST e2e suite.
    '--set',
    `channelManifests.http.image=${HTTP_IMAGE}`,
    '--set',
    'channelManifests.http.httpPort=4080',
    // Register the "echo" channel type against kubeclaw-channel-echo (sub-plan
    // C, built from kubeclaw-channel-template) — a minimal reference channel
    // for the many core files that only need identity/wiring (channel exists,
    // pod is Ready, IPC round-trips) rather than a real conversation. Nothing
    // in this checkout installs an "echo" instance yet (installEchoChannel()
    // below is written but not called from setup() — no current caller needs
    // a live instance, so we do not pay for a second pod on every run).
    // ponytail: registration only; wire installEchoChannel() into setup() once
    // a test file actually needs a running echo instance.
    '--set',
    `channelManifests.echo.image=${ECHO_IMAGE}`,
    '--set',
    'channelManifests.echo.httpPort=4080',
    // Restrict channel images to the local test images (kubeclaw-*) so
    // e2e/minikube-live-channel-install-from-image.test.ts's
    // CHANNEL_IMAGE_ALLOWLIST rejection assertion is meaningful.
    '--set-string',
    'orchestrator.channelImageAllowlist=kubeclaw-*',
    '--set',
    // 6 live files drive admin-shell tools via `kubectl exec ... node -e
    // "import(admin-shell.js)"`, which runs a FRESH Node process inside the
    // orchestrator's own container -- and therefore inside its memory cgroup.
    // Each such call re-imports the full admin-shell graph and re-runs
    // initDatabase() (src/db.ts:652), loading the whole sql.js DB into memory
    // and writing it back out. At the 512Mi chart default that repeatedly
    // OOM-killed the orchestrator: exit 137 in 6/6 files using the pattern,
    // 0/20 in files without it. Two of those files scored 0 passes.
    //
    // Raised for E2E ONLY. This is a test-harness artifact -- no production
    // path execs a second Node process into the orchestrator -- so the chart
    // default stays 512Mi. The real fix is to stop spawning a process per
    // tool call; this unblocks the suite meanwhile.
    'orchestrator.resources.limits.memory=1536Mi',
  ];
  const install = run('helm', setArgs, { timeout: 240_000, allowFail: true });
  if (!install.ok) {
    throw new Error(
      `helm install failed:\nstderr: ${install.stderr}\nstdout: ${install.stdout}`,
    );
  }
  console.log('✅ helm install complete\n');
}

// Instance name for the installed http channel. The Service will be
// kubeclaw-channel-e2e-http (kubeclaw-channel-<instance>).
const HTTP_INSTANCE = 'e2e-http';

// HTTP_CHANNEL_USERS value used for the installed channel's credentials
// Secret. alice:livepass and bob:bobpass match the KUBECLAW_LIVE_USER_A/B
// constants exported above — preserving these credentials exactly keeps the
// REST e2e suite working without any changes to the test files.
const HTTP_INSTANCE_USERS = `${KUBECLAW_LIVE_USER_A}:${KUBECLAW_LIVE_PASS_A},${KUBECLAW_LIVE_USER_B}:${KUBECLAW_LIVE_PASS_B}`;

/**
 * Install the http channel as instance "e2e-http" via the admin shell's
 * install_channel tool (Task 10, repo-split). Replaces the LLM-driven
 * bootstrap dialogue (bootstrap_channel_from_skill / postChatAndCollectReply)
 * that this task deleted along with the rest of the npm bootstrap path
 * (Tasks 8-9): deployChannel() is synchronous end-to-end (credentials
 * Secret, PVCs, Deployment, Service, and ingress NetworkPolicy are all
 * awaited before the tool call returns), so there is no bootstrap Job to
 * poll and no chat dialogue to drive here — just wait for the resulting
 * pod to reach Ready.
 *
 * The channel is installed as instance "e2e-http", producing the Service
 * kubeclaw-channel-e2e-http which the http port-forward targets.
 */
async function installHttpChannel(): Promise<void> {
  console.log(`🚀 Installing http channel (instance=${HTTP_INSTANCE})...`);

  // Pre-clean any stale leftovers from a reused (KUBECLAW_LIVE_KEEP=1)
  // namespace — a surviving Deployment/Service/NetworkPolicy/credentials
  // Secret would make install_channel collide with a previous run's
  // resources.
  for (const [kind, name] of [
    ['deployment', `kubeclaw-channel-${HTTP_INSTANCE}`],
    ['service', `kubeclaw-channel-${HTTP_INSTANCE}`],
    ['networkpolicy', `kubeclaw-channel-${HTTP_INSTANCE}-ingress`],
    ['secret', `kubeclaw-channel-${HTTP_INSTANCE}-credentials`],
  ] as const) {
    run(
      'kubectl',
      ['delete', kind, name, '-n', NAMESPACE, '--ignore-not-found'],
      { allowFail: true },
    );
  }

  const res = runAdminToolHttp('install_channel', {
    instance_name: HTTP_INSTANCE,
    channel_type: 'http',
    credentials: { HTTP_CHANNEL_USERS: HTTP_INSTANCE_USERS },
  });
  if (!res.ok || /^Error:/.test(res.stdout)) {
    throw new Error(
      `install_channel failed: ok=${res.ok} stdout=${res.stdout} stderr=${res.stderr}`,
    );
  }

  console.log('⏳ Waiting for installed http channel pod Ready...');
  await waitForPod(`app=kubeclaw-channel-${HTTP_INSTANCE}`, 360_000);
  console.log(
    `✅ http channel installed and pod Ready (svc/kubeclaw-channel-${HTTP_INSTANCE})\n`,
  );
}

// Instance name for an installed echo channel. Mirrors installHttpChannel()
// above; no test file calls this yet (see the "echo" registration comment in
// helmInstall's setArgs) — written for the identity/wiring files this
// channel type exists for, once one of them calls it.
const ECHO_INSTANCE = 'e2e-echo';

/** Install the echo channel as instance "e2e-echo" via install_channel. */
async function installEchoChannel(): Promise<void> {
  console.log(`🚀 Installing echo channel (instance=${ECHO_INSTANCE})...`);

  for (const [kind, name] of [
    ['deployment', `kubeclaw-channel-${ECHO_INSTANCE}`],
    ['service', `kubeclaw-channel-${ECHO_INSTANCE}`],
    ['networkpolicy', `kubeclaw-channel-${ECHO_INSTANCE}-ingress`],
    ['secret', `kubeclaw-channel-${ECHO_INSTANCE}-credentials`],
  ] as const) {
    run(
      'kubectl',
      ['delete', kind, name, '-n', NAMESPACE, '--ignore-not-found'],
      { allowFail: true },
    );
  }

  const res = runAdminToolHttp('install_channel', {
    instance_name: ECHO_INSTANCE,
    channel_type: 'echo',
    credentials: {},
  });
  if (!res.ok || /^Error:/.test(res.stdout)) {
    throw new Error(
      `install_channel failed: ok=${res.ok} stdout=${res.stdout} stderr=${res.stderr}`,
    );
  }

  console.log('⏳ Waiting for installed echo channel pod Ready...');
  await waitForPod(`app=kubeclaw-channel-${ECHO_INSTANCE}`, 360_000);
  console.log(
    `✅ echo channel installed and pod Ready (svc/kubeclaw-channel-${ECHO_INSTANCE})\n`,
  );
}

async function startPortForward(): Promise<void> {
  // The installed channel Service is named after the channel instance
  // (kubeclaw-channel-<instance>), NOT the old helm channel name. The http
  // channel in global setup uses instance "e2e-http", so the Service is
  // kubeclaw-channel-e2e-http.
  console.log(
    `🔌 Port-forward svc/kubeclaw-channel-${HTTP_INSTANCE} → localhost:${KUBECLAW_LIVE_HTTP_LOCAL_PORT}`,
  );
  // Auto-restart wrapper: `kubectl port-forward` exits cleanly when the
  // underlying TCP connection is reset (e.g. by a transient channel-pod
  // hiccup or idle-timeout). Tests reconnect; we restart the forwarder
  // transparently. sleep 0.1 (was 1s) minimises the unavailable window
  // during which in-flight requests would queue or fail.
  portForwardProcess = spawn(
    'bash',
    [
      '-c',
      `while true; do >&2 echo "[port-forward restart $(date +%T)] http"; kubectl port-forward -n ${NAMESPACE} svc/kubeclaw-channel-${HTTP_INSTANCE} ${KUBECLAW_LIVE_HTTP_LOCAL_PORT}:80 || true; sleep 0.1; done`,
    ],
    { stdio: ['ignore', 'ignore', 'inherit'], detached: true },
  );

  // Wait for the port to accept connections.
  for (let i = 0; i < 15; i++) {
    await sleep(1000);
    const nc = spawnSync(
      'nc',
      ['-z', 'localhost', String(KUBECLAW_LIVE_HTTP_LOCAL_PORT)],
      { stdio: 'pipe' },
    );
    if (nc.status === 0) {
      console.log(
        `✅ Port-forward live on :${KUBECLAW_LIVE_HTTP_LOCAL_PORT}\n`,
      );
      return;
    }
  }
  throw new Error('Port-forward did not come up within 15s');
}

async function startRedisPortForward(): Promise<void> {
  // Look up the Redis admin password from the chart-managed Secret so the
  // test can authenticate as the 'orchestrator' ACL user.
  const pwdLookup = run(
    'kubectl',
    [
      'get',
      'secret',
      '-n',
      NAMESPACE,
      'kubeclaw-redis',
      '-o',
      'jsonpath={.data.admin-password}',
    ],
    { allowFail: true },
  );
  if (!pwdLookup.ok || !pwdLookup.stdout) {
    throw new Error('failed to read kubeclaw-redis admin-password Secret');
  }
  const password = Buffer.from(pwdLookup.stdout, 'base64').toString('utf8');
  KUBECLAW_LIVE_REDIS_URL = `redis://orchestrator:${password}@localhost:${KUBECLAW_LIVE_REDIS_LOCAL_PORT}`;
  // Publish it for the SHARED Redis gate in e2e/setup.ts, which otherwise
  // falls back to redis://localhost:6379 (getRedisUrl, e2e/setup.ts:51) --
  // the regular suite's default, not this suite's port-forward on
  // KUBECLAW_LIVE_REDIS_LOCAL_PORT with credentials.
  //
  // Without this, any live file using that gate silently SKIPS every test:
  //   "Redis not available at redis://localhost:6379 after 24 attempts"
  // minikube-live-channel-upgrade reported 0 failed / 6 skipped, which reads
  // as a clean run but executed nothing.
  process.env.KUBECLAW_REDIS_URL = KUBECLAW_LIVE_REDIS_URL;

  console.log(
    `🔌 Port-forward svc/kubeclaw-redis → localhost:${KUBECLAW_LIVE_REDIS_LOCAL_PORT}`,
  );
  // Target the Pod directly (not svc/) so the forward survives Service
  // endpoint changes (e.g. when a rolling restart rotates the ready pod).
  // sleep 0.1 (was 1s) minimises the ECONNREFUSED window for ioredis retries.
  redisPortForwardProcess = spawn(
    'bash',
    [
      '-c',
      `while true; do
        >&2 echo "[port-forward restart $(date +%T)] redis"
        POD=$(kubectl get pod -n ${NAMESPACE} -l app=kubeclaw-redis -o jsonpath='{.items[0].metadata.name}' 2>/dev/null)
        if [ -n "$POD" ]; then
          kubectl port-forward -n ${NAMESPACE} "pod/$POD" ${KUBECLAW_LIVE_REDIS_LOCAL_PORT}:6379 || true
        fi
        sleep 0.1
      done`,
    ],
    { stdio: ['ignore', 'ignore', 'inherit'], detached: true },
  );
  for (let i = 0; i < 15; i++) {
    await sleep(1000);
    const nc = spawnSync(
      'nc',
      ['-z', 'localhost', String(KUBECLAW_LIVE_REDIS_LOCAL_PORT)],
      { stdio: 'pipe' },
    );
    if (nc.status === 0) {
      console.log(
        `✅ Redis port-forward live on :${KUBECLAW_LIVE_REDIS_LOCAL_PORT}\n`,
      );
      return;
    }
  }
  throw new Error('Redis port-forward did not come up within 15s');
}

async function startTestOauthPortForward(): Promise<void> {
  console.log(
    `🔌 Port-forward svc/kubeclaw-cap-test-oauth → localhost:${KUBECLAW_LIVE_TEST_OAUTH_LOCAL_PORT}`,
  );
  // Tests need to follow the /authorize redirect from the host machine, so we
  // port-forward the in-cluster OIDC provider. This is read-only; no Secret
  // or credentials are exposed.
  testOauthPortForwardProcess = spawn(
    'bash',
    [
      '-c',
      // The capability Service exposes port 8080 (same as the container port).
      `while true; do >&2 echo "[port-forward restart $(date +%T)] test-oauth"; kubectl port-forward -n ${NAMESPACE} svc/kubeclaw-cap-test-oauth ${KUBECLAW_LIVE_TEST_OAUTH_LOCAL_PORT}:8080 || true; sleep 0.1; done`,
    ],
    { stdio: ['ignore', 'ignore', 'inherit'], detached: true },
  );

  for (let i = 0; i < 15; i++) {
    await sleep(1000);
    const nc = spawnSync(
      'nc',
      ['-z', 'localhost', String(KUBECLAW_LIVE_TEST_OAUTH_LOCAL_PORT)],
      { stdio: 'pipe' },
    );
    if (nc.status === 0) {
      console.log(
        `✅ Port-forward live on :${KUBECLAW_LIVE_TEST_OAUTH_LOCAL_PORT}\n`,
      );
      return;
    }
  }
  throw new Error('test-oauth port-forward did not come up within 15s');
}

async function startOauthWebchatPortForward(): Promise<void> {
  // The bootstrapped channel Service is named after the bootstrap instance
  // (kubeclaw-channel-<instance_name>), NOT the old helm channel name. The
  // oauth bootstrap e2e uses instance "e2e-oauth", so the Service is
  // kubeclaw-channel-e2e-oauth. (Pre-cutover this was kubeclaw-channel-oauth-webchat.)
  console.log(
    `🔌 Port-forward svc/kubeclaw-channel-e2e-oauth → localhost:${KUBECLAW_LIVE_OAUTH_WEBCHAT_LOCAL_PORT} (fire-and-forget; Service created post-bootstrap)`,
  );
  // ponytail: sleep 2, not 0.1, and no restart banner. This forward is
  // fire-and-forget against a Service that only exists in the ONE file that
  // bootstraps oauth-webchat; in every other live file kubectl exits
  // immediately with NotFound, so at sleep 0.1 the loop free-spun at ~2-10
  // kubectl spawns/sec for the file's whole duration -- measured at 2,419
  // failed attempts in 19 minutes, all of it load on the single-node API
  // server. 2s still reconnects fast enough for the file that needs it.
  oauthWebchatPortForwardProcess = spawn(
    'bash',
    [
      '-c',
      `while true; do kubectl port-forward -n ${NAMESPACE} svc/kubeclaw-channel-e2e-oauth ${KUBECLAW_LIVE_OAUTH_WEBCHAT_LOCAL_PORT}:80 2>/dev/null || true; sleep 2; done`,
    ],
    { stdio: ['ignore', 'ignore', 'inherit'], detached: true },
  );
  // Do not wait for the port to become connectable — the oauth-webchat Service
  // only exists after the bootstrap e2e registers the channel. The bash wrapper
  // auto-retries every 0.1 s, so it will connect naturally once the Service appears.
}

async function startAdminPortForward(): Promise<void> {
  // Read the auto-generated admin HTTP password from the chart-managed Secret.
  const pwdLookup = run(
    'kubectl',
    [
      'get',
      'secret',
      '-n',
      NAMESPACE,
      'kubeclaw-secrets',
      '-o',
      'jsonpath={.data.admin-http-password}',
    ],
    { allowFail: true },
  );
  if (!pwdLookup.ok || !pwdLookup.stdout) {
    throw new Error('failed to read kubeclaw-secrets admin-http-password');
  }
  KUBECLAW_LIVE_ADMIN_PASS = Buffer.from(pwdLookup.stdout, 'base64').toString(
    'utf8',
  );

  console.log(
    `🔌 Port-forward svc/kubeclaw-admin → localhost:${KUBECLAW_LIVE_ADMIN_LOCAL_PORT}`,
  );
  adminPortForwardProcess = spawn(
    'bash',
    [
      '-c',
      `while true; do >&2 echo "[port-forward restart $(date +%T)] admin"; kubectl port-forward -n ${NAMESPACE} svc/kubeclaw-admin ${KUBECLAW_LIVE_ADMIN_LOCAL_PORT}:9090 || true; sleep 0.1; done`,
    ],
    { stdio: ['ignore', 'ignore', 'inherit'], detached: true },
  );

  for (let i = 0; i < 15; i++) {
    await sleep(1000);
    const nc = spawnSync(
      'nc',
      ['-z', 'localhost', String(KUBECLAW_LIVE_ADMIN_LOCAL_PORT)],
      { stdio: 'pipe' },
    );
    if (nc.status === 0) {
      console.log(
        `✅ Admin port-forward live on :${KUBECLAW_LIVE_ADMIN_LOCAL_PORT}\n`,
      );
      return;
    }
  }
  throw new Error('Admin port-forward did not come up within 15s');
}

/**
 * Exported for tests that restart the channel pod — `kubectl port-forward`
 * dies when its backing pod is deleted, so the test re-runs setup.
 *
 * Kills the entire process group (bash wrapper + kubectl child) rather than
 * just the bash parent, then waits for the OS to release the listen port
 * before starting a new wrapper. Without this, the new kubectl fails with
 * "bind: address already in use" and the loop spins until TIME_WAIT expires.
 */
export async function restartChannelPortForward(): Promise<void> {
  if (portForwardProcess?.pid) {
    try {
      process.kill(-portForwardProcess.pid, 'SIGTERM');
    } catch {
      try {
        portForwardProcess.kill();
      } catch {
        /* ignore */
      }
    }
    portForwardProcess = null;
  }
  // Belt-and-braces: kill any stray kubectl holding the HTTP port.
  spawnSync('bash', [
    '-c',
    `pkill -f 'kubectl port-forward.*channel-${HTTP_INSTANCE}.*${KUBECLAW_LIVE_HTTP_LOCAL_PORT}:80' || true; pkill -f 'kubectl port-forward.*${KUBECLAW_LIVE_HTTP_LOCAL_PORT}:80' || true`,
  ]);
  // Give the OS TIME_WAIT to clear the listen socket (typically <1 s).
  await sleep(1000);
  await startPortForward();
}

async function teardownImpl() {
  // Kill the bash wrapper AND its child kubectl process. The wrapper restarts
  // kubectl in a loop, so killing only the wrapper leaves a stray kubectl.
  const killTree = (p: ChildProcess | null) => {
    if (!p?.pid) return;
    try {
      process.kill(-p.pid, 'SIGTERM');
    } catch {
      try {
        p.kill();
      } catch {
        /* ignore */
      }
    }
  };
  killTree(portForwardProcess);
  portForwardProcess = null;
  killTree(redisPortForwardProcess);
  redisPortForwardProcess = null;
  killTree(oauthWebchatPortForwardProcess);
  oauthWebchatPortForwardProcess = null;
  killTree(testOauthPortForwardProcess);
  testOauthPortForwardProcess = null;
  killTree(adminPortForwardProcess);
  adminPortForwardProcess = null;
  // Belt-and-braces: kill any lingering kubectl port-forward that targets our ports.
  spawnSync('bash', [
    '-c',
    `pkill -f 'kubectl port-forward.*${KUBECLAW_LIVE_HTTP_LOCAL_PORT}:80' || true`,
  ]);
  spawnSync('bash', [
    '-c',
    `pkill -f 'kubectl port-forward.*${KUBECLAW_LIVE_OAUTH_WEBCHAT_LOCAL_PORT}:80' || true`,
  ]);
  spawnSync('bash', [
    '-c',
    `pkill -f 'kubectl port-forward.*${KUBECLAW_LIVE_TEST_OAUTH_LOCAL_PORT}:8080' || true`,
  ]);
  spawnSync('bash', [
    '-c',
    `pkill -f 'kubectl port-forward.*${KUBECLAW_LIVE_REDIS_LOCAL_PORT}:6379' || true`,
  ]);
  spawnSync('bash', [
    '-c',
    `pkill -f 'kubectl port-forward.*${KUBECLAW_LIVE_ADMIN_LOCAL_PORT}:9090' || true`,
  ]);

  if (mockLlmStarted) {
    await stopMockLLMServer();
    mockLlmStarted = false;
  }

  // Diagnostic escape hatch: KUBECLAW_LIVE_KEEP=1 leaves the namespace and all
  // resources in place so pod logs can be inspected post-run. Remember to
  // `helm uninstall` / `kubectl delete ns kubeclaw-live` manually afterward.
  if (process.env.KUBECLAW_LIVE_KEEP) {
    console.log(
      `⚠️  KUBECLAW_LIVE_KEEP set — leaving namespace ${NAMESPACE} intact for inspection.`,
    );
    return;
  }

  // Always uninstall — this is our own isolated namespace.
  run('helm', ['uninstall', RELEASE, '--namespace', NAMESPACE], {
    allowFail: true,
  });
  run(
    'kubectl',
    ['delete', 'namespace', NAMESPACE, '--ignore-not-found', '--timeout=60s'],
    { allowFail: true, timeout: 90_000 },
  );
}

// Vitest 4: globalSetup's default export should return the teardown function.
// Also re-exported as a named `teardown` for tooling that uses the old contract.
export default async function setup() {
  console.log('🚀 minikube-live global setup starting...\n');
  await ensureMinikube();
  await ensureIstio();
  await ensureImage(
    'kubeclaw-agent:latest',
    'container/Dockerfile',
    '.',
    // Verify tool-server.js is present — a stale image built from the
    // orchestrator Dockerfile will be missing this file and cause tool
    // pod jobs to fail with MODULE_NOT_FOUND at runtime.
    ['/app/dist/tool-server.js'],
    // Force rebuild when src/, container/, or root build files change.
    ['src', 'container', 'package.json', 'tsconfig.json'],
  );
  // The orchestrator image is also used by channel pods (different command).
  await ensureImage(
    'kubeclaw-orchestrator:latest',
    'Dockerfile',
    '.',
    [],
    ['src', 'package.json', 'tsconfig.json', 'Dockerfile'],
  );
  await ensureImage(
    'kubeclaw-test-mcp:latest',
    'e2e/fixtures/test-mcp-server/Dockerfile',
    'e2e/fixtures/test-mcp-server',
  );
  await ensureImage(
    'kubeclaw-test-embedding:latest',
    'e2e/fixtures/test-embedding-server/Dockerfile',
    'e2e/fixtures/test-embedding-server',
  );
  await ensureImage(
    'kubeclaw-test-ircd:latest',
    'e2e/fixtures/test-ircd/Dockerfile',
    'e2e/fixtures/test-ircd',
  );
  await ensureImage(
    'kubeclaw-test-oauth:latest',
    'e2e/fixtures/test-oauth-provider/Dockerfile',
    'e2e/fixtures/test-oauth-provider',
  );
  // kubeclaw-channel-echo and kubeclaw-channel-http now exist as real
  // first-party images (sub-plans C and D) — the fixture that used to stand
  // in for them (built FROM kubeclaw-orchestrator:latest, see git history
  // for e2e/fixtures/channel-image/) is gone.
  ensureExternalChannelImage(ECHO_IMAGE, 'KUBECLAW_CHANNEL_TEMPLATE_CHECKOUT', 'echo');
  ensureExternalChannelImage(HTTP_IMAGE, 'KUBECLAW_CHANNEL_HTTP_CHECKOUT', 'http');

  // cert-manager is not needed here: this harness always installs core's
  // chart with credentialInjection.mode=off (see `--set
  // credentialInjection.mode=off` below), and core's chart has no
  // cert-manager.io templates of its own (that moved to kubeclaw-infra's
  // internal-ca.yaml). See setup/minikube.ts for the --with-infra path,
  // which is the only place core still installs cert-manager.

  // Resolve which LLM the release should point at. MOCK_MODE swaps the real
  // provider for the e2e mock LLM server (e2e/lib/mock-llm-server.ts),
  // reachable from in-cluster pods via host.minikube.internal (see
  // getMinikubeHostGatewayIp() above for why the raw IP is required).
  let llm = { baseUrl: LIVE_BASE_URL, model: LIVE_MODEL, apiKey: LIVE_API_KEY };
  if (MOCK_MODE) {
    console.log(`🤖 KUBECLAW_LIVE_MOCK=1 — starting mock LLM server...`);
    await startMockLLMServer({ port: MOCK_LLM_PORT });
    mockLlmStarted = true;
    const hostIp = getMinikubeHostGatewayIp();
    llm = {
      baseUrl: `http://${hostIp}:${MOCK_LLM_PORT}/v1`,
      model: 'test/model',
      apiKey: 'mock-key',
    };
    console.log(`✅ mock LLM reachable in-cluster at ${llm.baseUrl}\n`);
  }

  await helmInstall(llm);

  // `helm upgrade` with the :latest tag does NOT roll the orchestrator
  // Deployment when only its baseline ConfigMaps changed (e.g. a newly-added
  // entry in channelManifests). The kubeclaw-channel-manifests-baseline
  // ConfigMap volume mount only picks up the change on the kubelet's next
  // periodic sync (up to ~60-90s), so on a REUSED namespace the surviving
  // orchestrator pod can still see a stale baseline for a few seconds after
  // `helm upgrade` returns — install_channel against that channel_type would
  // then fail with "unknown channel type" (getMergedChannelManifests missing
  // the new/changed entry). Force a rollout restart so the orchestrator
  // always re-reads the current baseline immediately (and runs the
  // freshly-built image).
  console.log(
    '♻️  Restarting orchestrator to re-reconcile baseline manifests...',
  );
  run('kubectl', [
    'rollout',
    'restart',
    'deployment/kubeclaw-orchestrator',
    '-n',
    NAMESPACE,
  ]);
  await sleep(3000);
  console.log('⏳ Waiting for orchestrator pod Ready...');
  await waitForPod('app=kubeclaw-orchestrator', 240_000);
  console.log('⏳ Waiting for redis pod Ready...');
  await waitForPod('app=kubeclaw-redis', 180_000);
  console.log('⏳ Waiting for test embedding pod Ready...');
  await waitForPod('app=kubeclaw-cap-test-embed', 240_000);
  console.log('⏳ Waiting for test ircd pod Ready...');
  await waitForPod('app=kubeclaw-cap-test-ircd', 240_000);
  console.log('⏳ Waiting for test oauth provider pod Ready...');
  await waitForPod('app=kubeclaw-cap-test-oauth', 240_000);
  // The test MCP capability is installed at runtime by the test itself,
  // so we don't wait for it here.

  // Port-forwards for redis, oauth-webchat (fire-and-forget), test-oauth, and
  // admin must come up before we can bootstrap http (bootstrap uses admin /chat).
  // Evict port-forward orphans left by any previously-killed run, ONCE,
  // before the first forward is started. These forwards are detached
  // `while true; do kubectl ...; done` wrappers that survive a killed run by
  // design, so a run that dies before teardown always leaks one and the next
  // run cannot bind the port (observed: channel-manifest-registry and
  // channel-sidecar each executed 0/0 tests because :14083 was still held).
  //
  // MUST NOT live inside startPortForward(): that function is called twice,
  // and the second call would reclaim -- i.e. KILL -- the redis/oauth/admin
  // forwards started in between. That exact regression took Redis down and
  // skipped all 11 capabilities tests with ECONNREFUSED on :16381.
  reclaimAllLivePorts();
  await startRedisPortForward();
  await startOauthWebchatPortForward();
  await startTestOauthPortForward();
  await startAdminPortForward();

  if (MOCK_MODE) {
    // Declarative install already created the Deployment inside helmInstall()
    // above — no LLM dialogue to run, just wait for the pod.
    console.log('⏳ Waiting for declaratively-installed http channel pod Ready...');
    await waitForPod(`app=kubeclaw-channel-${HTTP_INSTANCE}`, 240_000);
    console.log(
      `✅ http channel installed declaratively and pod Ready (svc/kubeclaw-channel-${HTTP_INSTANCE})\n`,
    );
  } else {
    // Install the http channel via the admin shell's install_channel tool so
    // the channel is live at svc/kubeclaw-channel-e2e-http before the REST
    // e2e suite starts. The port-forward is started after the channel is ready.
    await installHttpChannel();
  }

  // Start the http port-forward AFTER the channel pod is Ready — the Service
  // exists now, so the forward will connect on the first attempt.
  await startPortForward();

  console.log('✅ minikube-live global setup complete\n');

  return teardownImpl;
}

export { teardownImpl as teardown };

import { execSync, spawn, spawnSync } from 'child_process';
import { existsSync, mkdirSync, readdirSync, statSync } from 'fs';
import { createConnection } from 'net';
import { join } from 'path';

/**
 * Newest mtime (ms since epoch) across the given files/directories, recursing
 * into directories. Missing paths are skipped. Returns 0 if nothing matched.
 */
function newestMtimeMs(paths: string[]): number {
  let newest = 0;
  const walk = (p: string): void => {
    let st;
    try {
      st = statSync(p);
    } catch {
      return; // vanished mid-walk — ignore
    }
    if (st.isDirectory()) {
      for (const entry of readdirSync(p)) {
        if (entry === 'node_modules' || entry === '.git') continue;
        walk(join(p, entry));
      }
    } else if (st.mtimeMs > newest) {
      newest = st.mtimeMs;
    }
  };
  for (const p of paths) walk(p);
  return newest;
}

/**
 * Decide whether a `:latest` image in the minikube daemon needs rebuilding.
 *
 * Returns true when the image is absent, when any tracked source path is newer
 * than the image's build time, or when KC_E2E_REBUILD=1 forces it. This closes
 * the silent-staleness trap where an out-of-date `:latest` (built before a code
 * change) is reused, so pods run stale code and tests fail for reasons that look
 * nothing like a stale image (e.g. a new route 404ing).
 */
function imageNeedsRebuild(imageRef: string, sourcePaths: string[]): boolean {
  if (process.env.KC_E2E_REBUILD === '1') return true;
  const inspect = spawnSync(
    'bash',
    [
      '-c',
      `eval $(minikube docker-env) && docker image inspect ${imageRef} -f "{{.Created}}" 2>/dev/null`,
    ],
    { encoding: 'utf8', stdio: 'pipe' },
  );
  if (inspect.status !== 0 || !inspect.stdout.trim()) return true; // absent
  const createdMs = Date.parse(inspect.stdout.trim());
  if (!Number.isFinite(createdMs)) return true; // unparseable — rebuild to be safe
  return newestMtimeMs(sourcePaths) > createdMs;
}

// The echo and http channel images this repo does not build from source —
// their Dockerfiles live in kubeclaw-channel-template (echo) and
// kubeclaw-channel-http (http), sibling repos of this one. Overridable so CI
// (or a developer) can point at a real published tag once one exists.
export const ECHO_IMAGE =
  process.env.KUBECLAW_E2E_CHANNEL_ECHO_IMAGE ?? 'kubeclaw-channel-echo:latest';
export const HTTP_IMAGE =
  process.env.KUBECLAW_E2E_CHANNEL_HTTP_IMAGE ?? 'kubeclaw-channel-http:latest';

/**
 * Ensure a channel image this repo cannot build from source exists in
 * minikube's Docker daemon. Same check-then-build spawnSync shape as the
 * mock-llm/agent/orchestrator blocks below: a "check" with stdio: 'pipe',
 * then a "build" with stdio: 'inherit' if it's missing. If the image is
 * already present (built by a developer, or pre-pulled in CI), skip. If not,
 * and a checkout path is given via env, build from it. Otherwise, warn and
 * let the e2e files that need it fail with an actionable message instead of
 * a mysterious ImagePullBackOff.
 */
function ensureChannelImage(image: string, checkoutEnv: string, label: string): void {
  console.log(`🐳 Checking for ${image} in minikube...`);
  try {
    const checkResult = spawnSync(
      'bash',
      ['-c', `eval $(minikube docker-env) && docker image inspect ${image} -f "{{.Id}}" 2>/dev/null`],
      { encoding: 'utf8', stdio: 'pipe' },
    );
    if (checkResult.status === 0 && checkResult.stdout.trim()) {
      console.log(`✅ ${image} already present, skipping build\n`);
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
    console.log(`🔨 Building ${image} from ${checkout} inside minikube Docker daemon...`);
    const buildResult = spawnSync(
      'bash',
      ['-c', `eval $(minikube docker-env) && docker build -t ${image} ${checkout}`],
      { encoding: 'utf8', stdio: 'inherit', timeout: 120_000 },
    );
    if (buildResult.status !== 0) {
      throw new Error(`${label} channel image build failed with exit code ${buildResult.status}`);
    }
    console.log(`✅ ${image} built\n`);
  } catch (err) {
    console.warn(`⚠️  Could not ensure ${image}: ${err}\n`);
  }
}

// Port used to forward kubeclaw-redis to the host for e2e tests
// We use a non-standard port to avoid colliding with any host-local Redis.
export const KUBECLAW_REDIS_LOCAL_PORT = 16379;

const CHART_DIR = './helm/kubeclaw';
const RELEASE = 'kubeclaw';
const NAMESPACE = 'kubeclaw';
let E2E_REDIS_PASSWORD = 'kubeclaw-e2e-redis-pass';
const REDIS_READY_TIMEOUT = 90_000;

// Keep a reference so teardown can kill the port-forward process
let portForwardProcess: ReturnType<typeof spawn> | null = null;

// Track whether global-setup installed kubeclaw (so teardown only uninstalls
// what it installed, never a pre-existing user installation).
let kubeclawInstalledBySetup = false;

function sleep(ms: number) {
  return new Promise<void>((resolve) => setTimeout(resolve, ms));
}

async function waitForRedisPod(): Promise<void> {
  console.log('⏳ Waiting for Redis pod to be Running...');
  const deadline = Date.now() + REDIS_READY_TIMEOUT;
  while (Date.now() < deadline) {
    const result = spawnSync(
      'kubectl',
      [
        'get',
        'pods',
        '-n',
        NAMESPACE,
        '-l',
        'app=kubeclaw-redis',
        '-o',
        'jsonpath={.items[0].status.phase}',
      ],
      { encoding: 'utf8' },
    );
    if (result.stdout === 'Running') return;
    await sleep(3000);
  }
  throw new Error(`Redis pod not Running after ${REDIS_READY_TIMEOUT}ms`);
}

/**
 * E2E Global Setup
 *
 * Runs once before all test suites
 */

/**
 * Resolve once nothing is accepting connections on `port`, or after `timeoutMs`.
 * Returns true if the port became free, false on timeout (caller decides whether
 * that is fatal — the subsequent bind will produce the clearer error).
 */
async function waitForPortFree(port: number, timeoutMs: number): Promise<boolean> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const inUse = await new Promise<boolean>((resolve) => {
      const sock = createConnection({ port, host: '127.0.0.1' });
      const done = (v: boolean) => {
        sock.destroy();
        resolve(v);
      };
      sock.once('connect', () => done(true));
      sock.once('error', () => done(false));
      setTimeout(() => done(false), 1000);
    });
    if (!inUse) return true;
    await sleep(250);
  }
  return false;
}


/**
 * Delete PersistentVolumes stuck in `Released`.
 *
 * Every install creates 8 PVCs. Deleting the namespace releases the PVs but
 * does not reliably reclaim them, so `Released` PVs accumulate and the minikube
 * storage-provisioner eventually crash-loops (observed exit 255, 62 restarts)
 * and stops binding new PVCs. Pods then sit Pending on "unbound immediate
 * PersistentVolumeClaims", beforeAll hooks time out, and the resulting killed
 * runs skip teardown — leaking more PVs. Self-reinforcing.
 *
 * Measured: 466 leaked PVs made a fresh install take 85-119s with a +/-30%
 * spread; after cleanup, 49-54s at +/-5%. The suite also does this to ITSELF
 * mid-run — one full run took PVs from 62 to 132 (44 Released) — which is why
 * this runs at SETUP as well as teardown: each phase then starts clean instead
 * of inheriting the previous phase's debris.
 *
 * Only `Released` PVs are touched. `Bound` ones are in use.
 */
function sweepReleasedPvs(label: string): void {
  const res = spawnSync(
    'bash',
    [
      '-c',
      "kubectl get pv --no-headers 2>/dev/null | awk '$5==\"Released\"{print $1}'",
    ],
    { encoding: 'utf8', stdio: 'pipe' },
  );
  const names = (res.stdout || '').split('\n').map((l) => l.trim()).filter(Boolean);
  if (names.length === 0) return;
  console.log(`🧹 [${label}] deleting ${names.length} Released PersistentVolume(s)`);
  // Batched: a single argv with hundreds of names can exceed the limit.
  for (let i = 0; i < names.length; i += 50) {
    spawnSync('kubectl', ['delete', 'pv', '--wait=false', ...names.slice(i, i + 50)], {
      encoding: 'utf8',
      stdio: 'pipe',
      timeout: 60_000,
    });
  }
}

export default async function setup() {
  console.log('🚀 E2E Global Setup starting...\n');

  // Before anything else: a phase that inherits leaked PVs from the previous
  // phase starts degraded (see sweepReleasedPvs).
  sweepReleasedPvs('setup');

  // Ensure results directory exists
  const resultsDir = join(process.cwd(), 'e2e', 'results');
  if (!existsSync(resultsDir)) {
    mkdirSync(resultsDir, { recursive: true });
  }

  // Check kubectl connection first — if it already works we don't need to
  // start minikube at all (e.g. kubeclaw profile, remote cluster, etc.)
  let kubernetesReady = false;
  try {
    execSync('kubectl cluster-info', { stdio: 'pipe', timeout: 10000 });
    kubernetesReady = true;
    console.log('✅ Kubernetes cluster is accessible\n');
  } catch {
    // kubectl not working yet — try to start minikube below
  }

  if (!kubernetesReady) {
    // Check if minikube is installed
    let minikubeInstalled = false;
    try {
      execSync('which minikube', { stdio: 'pipe' });
      minikubeInstalled = true;
    } catch {
      console.log(
        '❌ Minikube is not installed. Please install minikube first:',
      );
      console.log('   See: https://minikube.sigs.k8s.io/docs/start/\n');
    }

    // Check if minikube is running
    let minikubeRunning = false;
    if (minikubeInstalled) {
      try {
        execSync('minikube status', { stdio: 'pipe' });
        minikubeRunning = true;
        console.log('✅ Minikube is running\n');
      } catch {
        console.log('⚠️  Minikube is not running. Attempting to start...\n');

        // Try to start minikube
        try {
          console.log('   Starting minikube with docker driver...');
          execSync(
            'minikube start --driver=docker --memory=4096 --cpus=2 --wait=all',
            {
              stdio: 'inherit',
              timeout: 300000, // 5 minute timeout
            },
          );
          console.log('✅ Minikube started successfully\n');
          minikubeRunning = true;
        } catch (startError) {
          console.error('❌ Failed to start minikube automatically\n');
          console.error('   You can try starting it manually with:');
          console.error(
            '   minikube start --driver=docker --memory=4096 --cpus=2\n',
          );
          console.error('   Or run the setup command:');
          console.error('   make setup-minikube\n');
          throw new Error(
            'Minikube is required for E2E tests but could not be started. ' +
              'Please start minikube manually and try again.',
          );
        }
      }
    }

    if (minikubeRunning) {
      try {
        // Use minikube context
        execSync('kubectl config use-context minikube', { stdio: 'pipe' });
        execSync('kubectl cluster-info', { stdio: 'pipe' });
        console.log('✅ Kubernetes cluster is accessible\n');
        kubernetesReady = true;
      } catch {
        console.error(
          '❌ Kubernetes cluster not accessible even though minikube is running\n',
        );
        console.error('   Try the following commands:\n');
        console.error('   kubectl config use-context minikube');
        console.error('   kubectl cluster-info\n');
        throw new Error(
          'Kubernetes cluster is not accessible. ' +
            'Please ensure kubectl is configured correctly and try again.',
        );
      }
    } else {
      throw new Error(
        'Kubernetes is required for E2E tests but minikube is not available. ' +
          'Please install and start minikube before running E2E tests.',
      );
    }
  }

  // ── Build mock-llm container image into minikube Docker daemon ──────────
  console.log('🐳 Checking for kubeclaw-mock-llm:latest in minikube...');
  try {
    const checkResult = spawnSync(
      'bash',
      [
        '-c',
        'eval $(minikube docker-env) && docker image inspect kubeclaw-mock-llm:latest -f "{{.Id}}" 2>/dev/null',
      ],
      { encoding: 'utf8', stdio: 'pipe' },
    );
    if (checkResult.status === 0 && checkResult.stdout.trim()) {
      console.log(
        '✅ kubeclaw-mock-llm:latest already present, skipping build\n',
      );
    } else {
      console.log(
        '🔨 Building kubeclaw-mock-llm:latest inside minikube Docker daemon...',
      );
      const buildResult = spawnSync(
        'bash',
        [
          '-c',
          'eval $(minikube docker-env) && docker build -t kubeclaw-mock-llm:latest conformance/fixtures/mock-llm',
        ],
        { encoding: 'utf8', stdio: 'inherit', timeout: 120_000 },
      );
      if (buildResult.status !== 0) {
        throw new Error(
          `Mock LLM image build failed with exit code ${buildResult.status}`,
        );
      }
      console.log('✅ kubeclaw-mock-llm:latest built\n');
    }
  } catch (err) {
    console.warn(`⚠️  Could not build mock-llm image: ${err}\n`);
    // Non-fatal — tests that require the in-cluster mock LLM will skip or fail gracefully
  }

  // ── Ensure the echo and http channel images exist in minikube's Docker daemon ──
  ensureChannelImage(ECHO_IMAGE, 'KUBECLAW_CHANNEL_TEMPLATE_CHECKOUT', 'echo');
  ensureChannelImage(HTTP_IMAGE, 'KUBECLAW_CHANNEL_HTTP_CHECKOUT', 'http');

  // ── Build agent container image into minikube Docker daemon ─────────────
  // The tool-server and agent runner are both served from kubeclaw-agent:latest.
  // We skip the build if the image already exists in the minikube daemon.
  console.log('🐳 Checking for kubeclaw-agent:latest in minikube...');
  try {
    const checkResult = spawnSync(
      'bash',
      [
        '-c',
        'eval $(minikube docker-env) && docker image inspect kubeclaw-agent:latest -f "{{.Id}}" 2>/dev/null',
      ],
      { encoding: 'utf8', stdio: 'pipe' },
    );
    if (checkResult.status === 0 && checkResult.stdout.trim()) {
      console.log('✅ kubeclaw-agent:latest already present, skipping build\n');
    } else {
      console.log(
        '🔨 Building kubeclaw-agent:latest inside minikube Docker daemon...',
      );
      const buildResult = spawnSync(
        'bash',
        [
          '-c',
          'eval $(minikube docker-env) && docker build -t kubeclaw-agent:latest -f container/Dockerfile .',
        ],
        { encoding: 'utf8', stdio: 'inherit', timeout: 300_000 },
      );
      if (buildResult.status !== 0) {
        throw new Error(
          `Agent image build failed with exit code ${buildResult.status}`,
        );
      }
      console.log('✅ kubeclaw-agent:latest built\n');
    }
  } catch (err) {
    console.warn(`⚠️  Could not build agent image: ${err}\n`);
    // Non-fatal — tests that spawn agent jobs will skip or fail gracefully
  }

  // ── Build orchestrator container image into minikube Docker daemon ───────
  // The orchestrator image also runs channel pods (dist/channel-runner.js), so
  // it carries the bulk of the application code that changes during dev. Unlike
  // the agent/mock-llm images, we rebuild it whenever the source tree is newer
  // than the existing image — reusing a stale `:latest` silently runs old code.
  console.log('🐳 Checking for kubeclaw-orchestrator:latest in minikube...');
  try {
    const orchestratorSources = [
      'src',
      'package.json',
      'package-lock.json',
      'tsconfig.json',
      'Dockerfile',
    ];
    if (
      !imageNeedsRebuild('kubeclaw-orchestrator:latest', orchestratorSources)
    ) {
      console.log(
        '✅ kubeclaw-orchestrator:latest is up to date, skipping build\n',
      );
    } else {
      console.log(
        '🔨 Building kubeclaw-orchestrator:latest inside minikube Docker daemon (absent or source changed; set KC_E2E_REBUILD=1 to force)...',
      );
      const buildResult = spawnSync(
        'bash',
        [
          '-c',
          'eval $(minikube docker-env) && docker build -t kubeclaw-orchestrator:latest .',
        ],
        { encoding: 'utf8', stdio: 'inherit', timeout: 600_000 },
      );
      if (buildResult.status !== 0) {
        throw new Error(
          `Orchestrator image build failed with exit code ${buildResult.status}`,
        );
      }
      console.log('✅ kubeclaw-orchestrator:latest built\n');
    }
  } catch (err) {
    console.warn(`⚠️  Could not build orchestrator image: ${err}\n`);
  }

  // ── Install kubeclaw via Helm ────────────────────────────────────────────
  // Skip if kubeclaw is already deployed — we must not overwrite a live user
  // installation with test credentials, and teardown must not uninstall it.
  //
  // Set KUBECLAW_SKIP_HELM_INSTALL=true to bypass the helm install entirely
  // when no existing release is found. Useful for test suites (e.g. the istio
  // e2e suite) that perform their own helm install with custom values before
  // running vitest — this env var prevents global-setup from racing ahead and
  // installing a vanilla release that would cause the suite to silently skip.
  const existingRelease = spawnSync(
    'helm',
    ['status', RELEASE, '--namespace', NAMESPACE],
    { encoding: 'utf8', stdio: 'pipe' },
  );
  if (existingRelease.status === 0) {
    console.log(
      '✅ kubeclaw release already deployed — skipping helm install ' +
        '(teardown will also skip uninstall to preserve the live installation)\n',
    );
    kubeclawInstalledBySetup = false;
    // The live release auto-generated its own Redis admin password; the test
    // default would fail auth. Read the real password out of the secret so
    // every fork uses the same one the orchestrator pod is using.
    const livePwdLookup = spawnSync(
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
      { encoding: 'utf8', stdio: 'pipe' },
    );
    if (livePwdLookup.status === 0 && livePwdLookup.stdout) {
      const decoded = Buffer.from(livePwdLookup.stdout, 'base64').toString(
        'utf8',
      );
      if (decoded) {
        E2E_REDIS_PASSWORD = decoded;
        console.log(
          '🔑 Using live kubeclaw-redis admin password from secret\n',
        );
      }
    }
  } else if (process.env.KUBECLAW_SKIP_HELM_INSTALL === 'true') {
    console.log(
      '⏭️  KUBECLAW_SKIP_HELM_INSTALL=true — skipping helm install ' +
        '(the calling test suite is expected to manage its own kubeclaw installation)\n',
    );
  } else {
    // Pre-create the namespace with Helm ownership metadata so that helm can
    // manage it (the chart's namespace.yaml PATCHes it with pod-security labels).
    console.log('📦 Installing kubeclaw helm chart into kubeclaw namespace...');
    spawnSync('kubectl', ['create', 'namespace', NAMESPACE], {
      encoding: 'utf8',
    });
    spawnSync(
      'kubectl',
      ['label', 'namespace', NAMESPACE, 'app.kubernetes.io/managed-by=Helm'],
      { encoding: 'utf8' },
    );
    spawnSync(
      'kubectl',
      [
        'annotate',
        'namespace',
        NAMESPACE,
        `meta.helm.sh/release-name=${RELEASE}`,
        `meta.helm.sh/release-namespace=${NAMESPACE}`,
      ],
      { encoding: 'utf8' },
    );

    const installResult = spawnSync(
      'helm',
      [
        'upgrade',
        '--install',
        RELEASE,
        CHART_DIR,
        '--namespace',
        NAMESPACE,
        '--timeout',
        '120s',
        '--set',
        `namespace=${NAMESPACE}`,
        '--set',
        'secrets.anthropicApiKey=test-key',
        '--set',
        `redis.password=${E2E_REDIS_PASSWORD}`,
      ],
      { encoding: 'utf8', stdio: 'pipe' },
    );

    if (installResult.status !== 0) {
      console.error('helm install stderr:', installResult.stderr);
      throw new Error(
        `helm install failed with exit code ${installResult.status}`,
      );
    }
    console.log('✅ kubeclaw helm chart installed\n');
    kubeclawInstalledBySetup = true;
  }

  // When KUBECLAW_SKIP_HELM_INSTALL=true and no existing release was found,
  // the caller's test will install kubeclaw itself; the Redis pod and ACL
  // user don't exist yet, so waiting for them here would deadlock. Return
  // early — the test's beforeAll is responsible for cluster readiness.
  if (
    process.env.KUBECLAW_SKIP_HELM_INSTALL === 'true' &&
    !kubeclawInstalledBySetup
  ) {
    const existingRelease = spawnSync(
      'helm',
      ['status', RELEASE, '--namespace', NAMESPACE],
      { encoding: 'utf8', stdio: 'pipe' },
    );
    if (existingRelease.status !== 0) {
      console.log(
        '✅ E2E Global Setup complete (skipped post-install Redis wait + port-forward)\n',
      );
      return;
    }
  }

  // Wait for Redis pod to be ready before attempting port-forward
  await waitForRedisPod();
  console.log('✅ Redis pod running\n');

  // The Redis ACL init container disables the default user and creates named
  // users. Tests must authenticate as the "orchestrator" user which has full
  // permissions and uses the admin password from the Helm values.
  console.log('🔑 Verifying Redis ACL connectivity with orchestrator user...');
  try {
    const aclCheck = spawnSync(
      'kubectl',
      [
        'exec',
        '-n',
        NAMESPACE,
        'kubeclaw-redis-0',
        '--',
        'redis-cli',
        '--user',
        'orchestrator',
        '-a',
        E2E_REDIS_PASSWORD,
        'PING',
      ],
      { encoding: 'utf8', stdio: 'pipe' },
    );
    if (aclCheck.stdout?.trim() === 'PONG') {
      console.log('✅ Redis ACL verified (orchestrator user)\n');
    } else {
      console.warn(
        `⚠️  Redis ACL check returned: ${aclCheck.stdout?.trim()}\n`,
      );
    }
  } catch (err) {
    console.warn(`⚠️  Could not verify Redis ACL: ${err}\n`);
  }

  // Set up a port-forward so e2e tests can subscribe/publish to the SAME
  // Redis that the in-cluster adapter containers use (kubeclaw-redis).
  // Without this, host-side subscribers connect to a host-local Redis while
  // adapter pods publish to the in-cluster Redis, so pub/sub never matches.
  //
  // This is FATAL: tests that require Redis (e.g. sidecar-tool-pod.test.ts)
  // will hard-throw if Redis is null. Fail fast here with a clear message
  // rather than letting test workers surface an obscure "Redis not available"
  // error mid-run.
  console.log(
    `🔌 Starting kubectl port-forward kubeclaw-redis → localhost:${KUBECLAW_REDIS_LOCAL_PORT}`,
  );
  // Kill any stale port-forward from a previous run that might be holding the port.
  spawnSync(
    'pkill',
    ['-f', `port-forward.*${KUBECLAW_REDIS_LOCAL_PORT}:6379`],
    { stdio: 'pipe' },
  );
  // A fixed sleep here is not enough. `pkill` returns as soon as the signal is
  // sent, but the old holder's socket can stay bound for longer — and the
  // forward is a `bash -c "while true; do kubectl ..."` wrapper, so the inner
  // kubectl is a separate process that may outlive its parent by a moment.
  // Observed in practice: killing a run and immediately starting the next one
  // made global-setup fail with "port-forward failed after 30s", because 500ms
  // had elapsed but the port was still held. Poll until it is actually free.
  if (!(await waitForPortFree(KUBECLAW_REDIS_LOCAL_PORT, 10_000))) {
    // Still held. Waiting politely is not enough: an interrupted run leaves an
    // orphaned `kubectl port-forward` (the inner child of the bash restart
    // wrapper) that survives its parent, and `pkill -f` above can miss it if
    // the cmdline differs. Evict whoever actually owns the socket, by PID.
    // Evict EVERY holder, repeatedly — not just the first.
    //
    // Killing the bash restart wrapper does not kill the `kubectl` it most
    // recently spawned; that child is orphaned and keeps the socket. Each
    // interrupted run therefore leaves behind another orphan, and they
    // accumulate. Observed live: two orphaned `kubectl port-forward ...
    // 16379:6379` processes from earlier killed runs, one holding the port
    // and one queued behind it.
    //
    // The previous implementation took `head -1` and evicted a single PID, so
    // with two or more orphans it killed one and the next immediately bound
    // the port — the eviction could never converge and setup hung. Loop until
    // the port is genuinely free.
    for (let attempt = 0; attempt < 5; attempt++) {
      const owners = spawnSync(
        'bash',
        [
          '-c',
          `ss -ltnp 2>/dev/null | grep ':${KUBECLAW_REDIS_LOCAL_PORT} ' | grep -oE 'pid=[0-9]+' | cut -d= -f2 | sort -u`,
        ],
        { encoding: 'utf8' },
      );
      const pids = (owners.stdout || '')
        .split('\n')
        .map((l) => parseInt(l.trim(), 10))
        .filter((n) => Number.isInteger(n) && n > 0);
      if (pids.length === 0) break;
      console.log(
        `   Port ${KUBECLAW_REDIS_LOCAL_PORT} still held by pid(s) ${pids.join(', ')} — evicting`,
      );
      for (const pid of pids) {
        try {
          process.kill(pid, 'SIGKILL');
        } catch {}
      }
      if (await waitForPortFree(KUBECLAW_REDIS_LOCAL_PORT, 5_000)) break;
    }
    await waitForPortFree(KUBECLAW_REDIS_LOCAL_PORT, 15_000);
  }

  // `kubectl port-forward svc/X` resolves to a single backing pod at start
  // time and does not follow the service if that pod is deleted/replaced
  // (e.g. state-persistence.test.ts's deliberate `kubectl delete pod` on
  // kubeclaw-redis-0) — the process just exits, silently breaking Redis
  // connectivity for every test file that runs afterward. Wrap it in a
  // restart loop so a dropped forward re-resolves to the current pod.
  portForwardProcess = spawn(
    'bash',
    [
      '-c',
      `while true; do kubectl port-forward -n ${NAMESPACE} svc/kubeclaw-redis ${KUBECLAW_REDIS_LOCAL_PORT}:6379; sleep 1; done`,
    ],
    // detached:true + unref() makes the wrapper independent of the Vitest
    // main process so it survives Vitest's internal fork transitions when
    // spawning test worker processes. Teardown kills it by PID (and via the
    // belt-and-suspenders pkill, which also catches the inner kubectl child).
    { stdio: 'ignore', detached: true },
  );
  portForwardProcess.unref();

  // Wait for port-forward to establish (retry up to 30s — under fork
  // contention or a slow pod-scheduler the first few attempts may fail).
  let portReady = false;
  for (let i = 0; i < 15; i++) {
    await sleep(2000);
    const ncResult = spawnSync(
      'nc',
      ['-z', 'localhost', String(KUBECLAW_REDIS_LOCAL_PORT)],
      { stdio: 'pipe' },
    );
    if (ncResult.status === 0) {
      portReady = true;
      break;
    }
    console.log(`   Port-forward not ready yet, retrying... (${i + 1}/15)`);
  }
  if (!portReady) {
    portForwardProcess.kill();
    portForwardProcess = null;
    throw new Error(
      `Redis port-forward to localhost:${KUBECLAW_REDIS_LOCAL_PORT} failed after 30s. ` +
        `Check that the kubeclaw-redis pod is Running and svc/kubeclaw-redis exists in namespace ${NAMESPACE}.`,
    );
  }
  console.log(
    `✅ kubeclaw-redis port-forward active on localhost:${KUBECLAW_REDIS_LOCAL_PORT}\n`,
  );

  // Tell all test files to use this forwarded Redis.
  // Use the "orchestrator" ACL user which has full permissions.
  process.env.KUBECLAW_REDIS_URL = `redis://orchestrator:${E2E_REDIS_PASSWORD}@localhost:${KUBECLAW_REDIS_LOCAL_PORT}`;
  // Also set REDIS_URL so tests that use process.env.REDIS_URL pick up the same instance
  process.env.REDIS_URL = process.env.KUBECLAW_REDIS_URL;

  console.log('✅ E2E Global Setup complete\n');

  // Return the teardown so vitest actually runs it. A NAMED `teardown` export
  // is only honoured when setup is also a named `setup` export; with a default
  // export as setup, vitest never calls it. This file has had a default export
  // and a named teardown for its whole life, so the teardown below — killing
  // the redis port-forward, `helm uninstall`, deleting the namespace — has
  // never once executed. That is why the cluster accumulates leaked
  // deployments and stray port-forwards across runs.
  return teardown;
}

/**
 * E2E Global Teardown
 */
/**
 * Delete per-group capability Deployments left behind in the shared namespace.
 *
 * Tests that use a randomised group folder (filesystem-mcp-integration,
 * per-group-capability-scale-down, per-group-capabilities-integration,
 * per-group-mcp-consumer-integration) make the orchestrator provision a
 * Deployment named <capability>-<groupHash>. A new random group means a new
 * hash, so every run leaks a fresh one and nothing ever reaps it. Measured:
 * 5 leaked Deployments grew to 19 over a session of repeated runs, all stuck
 * in ImagePullBackOff and retrying forever.
 *
 * This matters for repeatability, not tidiness: the leak makes each run start
 * from a dirtier cluster than the last, so run N+1 is slower and flakier than
 * run N. That is drift, and it defeats any attempt to compare two runs.
 *
 * Discriminator is AGE, not readiness. Readiness looks tempting but is wrong:
 * per-group capabilities scale to zero by design (see
 * per-group-capability-wake-from-zero.test.ts), so a 0-replica Deployment is
 * routinely healthy and expected. Anything older than STALE_AFTER_MS cannot
 * belong to the run that just finished — e2e files complete in minutes — so
 * age cleanly separates "leaked by an earlier run" from "in use right now",
 * and it stays safe if another agent is running the suite concurrently.
 * ponytail: sweep at teardown rather than making each test clean up after
 * itself — one place to fix, and it also catches runs killed mid-flight.
 */
function sweepLeakedGroupCapabilities(): void {
  const res = spawnSync(
    'kubectl',
    [
      'get',
      'deployments',
      '-n',
      NAMESPACE,
      '-o',
      // NB: the backslashes must survive into the argv kubectl receives. A
      // single-quoted TS string turns \t / \n into real control characters,
      // and kubectl's jsonpath parser then dies with "unterminated quoted
      // string" — silently, because we ignore a non-zero exit.
      'jsonpath={range .items[*]}{.metadata.name}{"\\t"}{.metadata.creationTimestamp}{"\\n"}{end}',
    ],
    { encoding: 'utf8', stdio: 'pipe' },
  );
  if (res.status !== 0 || !res.stdout) return;

  // <capability>-<10-hex-char group hash>, the per-group reconciler's scheme.
  const perGroup = /^[a-z0-9-]+-[0-9a-f]{10}$/;
  // 10 min: a full parallel run is ~2 min, so this cannot match anything the
  // run that just finished created, while still reclaiming fast enough to
  // keep up with back-to-back runs. At 1h the leak outpaced the sweep
  // (deployments climbed 32 -> 34 -> 36 across three consecutive runs).
  const STALE_AFTER_MS = 10 * 60 * 1000;
  const cutoff = Date.now() - STALE_AFTER_MS;
  const stale = res.stdout
    .split('\n')
    .map((line) => line.split('\t'))
    .filter(([name, created]) => {
      if (!name || !perGroup.test(name)) return false;
      const t = Date.parse(created ?? '');
      return Number.isFinite(t) && t < cutoff;
    })
    .map(([name]) => name);

  if (stale.length === 0) return;
  console.log(
    `🧹 Sweeping ${stale.length} leaked per-group capability deployment(s)`,
  );
  spawnSync('kubectl', ['delete', 'deployment', '-n', NAMESPACE, ...stale], {
    encoding: 'utf8',
    stdio: 'pipe',
    timeout: 60_000,
  });
}

export async function teardown() {
  sweepLeakedGroupCapabilities();
  sweepReleasedPvs('teardown');

  if (portForwardProcess) {
    try {
      // Kill the whole process GROUP, not just the bash wrapper. The wrapper
      // is spawned detached, so it leads its own group; killing only the
      // wrapper leaves the `kubectl port-forward` it most recently spawned
      // running as an orphan, still holding the port. Those orphans
      // accumulate across interrupted runs and eventually stall setup.
      if (portForwardProcess.pid) {
        process.kill(-portForwardProcess.pid, 'SIGKILL');
      }
    } catch {
      // Group already gone — fall back to killing the wrapper alone.
      try {
        portForwardProcess.kill();
      } catch {
        // Best-effort — process may have already exited
      }
    }
    portForwardProcess = null;
  }
  // Belt-and-suspenders: pkill any stale kubectl port-forward for our port
  // in case the process handle was lost (e.g. after detached + unref).
  spawnSync(
    'pkill',
    ['-f', `port-forward.*${KUBECLAW_REDIS_LOCAL_PORT}:6379`],
    { stdio: 'pipe' },
  );

  // Only uninstall kubeclaw if global-setup installed it — never tear down a
  // pre-existing user installation.
  if (kubeclawInstalledBySetup) {
    spawnSync('helm', ['uninstall', RELEASE, '--namespace', NAMESPACE], {
      encoding: 'utf8',
      stdio: 'pipe',
    });
    spawnSync(
      'kubectl',
      ['delete', 'namespace', NAMESPACE, '--ignore-not-found', '--timeout=60s'],
      { encoding: 'utf8', stdio: 'pipe' },
    );
  }
}

import { stringify } from 'yaml';
import type {
  CapabilityResources,
  CapabilityStorage,
  ProbeConfig,
  CapabilityScheduling,
  CapabilityPodSecurity,
} from '../types.js';
import { getInjectionMode } from '../../credential-injection/mode.js';
import {
  sidecarContainerSpec,
  sidecarVolumes,
} from '../../credential-injection/sidecar-spec.js';
import { workloadEnvForSidecar } from '../../credential-injection/workload-env.js';

export function deploymentName(name: string): string {
  return `kubeclaw-cap-${name}`;
}

export interface CommonRenderArgs {
  name: string; // already prefixed
  namespace: string;
  component: string; // value for kubeclaw-component label
  image: string;
  port: number;
  env?: Record<string, string>;
  envFromSecrets?: string[];
  command?: string[];
  args?: string[];
  resources?: CapabilityResources;
  healthPath?: string;
  probe?: ProbeConfig;
  storage?: CapabilityStorage;
  scheduling?: CapabilityScheduling;
  podSecurity?: CapabilityPodSecurity;
  /**
   * Raw (unprefixed) capability name — e.g. "probe", not "kubeclaw-cap-probe".
   * Drives the kubeclaw/capability pod label (NetworkPolicy selection),
   * KUBECLAW_CAPABILITY env var, and — for cluster scope — the
   * kubeclaw-capability-<name> ServiceAccount name.
   */
  capabilityName?: string;
  /**
   * Deployment scope. Default 'cluster' (matches CapabilityBase.scope).
   * Group-scoped capabilities use their own credentialing model (no
   * dedicated ServiceAccount, no Redis IPC env, no credential sidecar).
   * installCapability()/reconcileAllOnStartup() in ../registry.ts and
   * ../reconciler.ts never call buildYaml() (this builder) for scope:
   * "group" specs at all — those are deployed on demand, one per group, by
   * src/per-group-capabilities/ instead.
   */
  scope?: 'cluster' | 'group';
}

// Mirrors src/config.ts's own fallbacks. Not imported from config.js directly
// because several builder tests (http.test.ts, mcp.test.ts, workflow.test.ts)
// vi.mock('../../config.js', ...) with a minimal shape (KUBECLAW_NAMESPACE
// only); importing named exports config.js doesn't mock would break those
// mocks at module-link time.
const CREDENTIAL_SIDECAR_IMAGE =
  process.env.CREDENTIAL_SIDECAR_IMAGE ?? 'envoyproxy/envoy:v1.31-latest';
const CREDENTIAL_SIDECAR_PORT = parseInt(
  process.env.CREDENTIAL_SIDECAR_PORT ?? '8443',
  10,
);
const METRICS_PORT = parseInt(process.env.METRICS_PORT ?? '9091', 10);

// Default resources for a capability that declares no `resources:` of its
// own. Sourced from values.yaml's capabilityPod.resources via the
// orchestrator's CAPABILITY_POD_RESOURCES_VALUES env var (raw K8s
// requests/limits shape, set by orchestrator.yaml). Falls back to
// values.yaml's own defaults (256Mi/100m req, 512Mi/500m limit) if the env
// var is absent or unparseable, so unit tests and non-Helm invocations still
// get a sane default.
interface RawPodResources {
  requests?: { memory?: string; cpu?: string };
  limits?: { memory?: string; cpu?: string };
}
function parseDefaultPodResources(): {
  memReq: string;
  memLim: string;
  cpuReq: string;
  cpuLim: string;
} {
  const fallback = {
    memReq: '256Mi',
    memLim: '512Mi',
    cpuReq: '100m',
    cpuLim: '500m',
  };
  const raw = process.env.CAPABILITY_POD_RESOURCES_VALUES;
  if (!raw) return fallback;
  try {
    const parsed = JSON.parse(raw) as RawPodResources;
    return {
      memReq: parsed.requests?.memory ?? fallback.memReq,
      cpuReq: parsed.requests?.cpu ?? fallback.cpuReq,
      memLim: parsed.limits?.memory ?? fallback.memLim,
      cpuLim: parsed.limits?.cpu ?? fallback.cpuLim,
    };
  } catch {
    return fallback;
  }
}
const DEFAULT_POD_RESOURCES = parseDefaultPodResources();

// keep in sync with helm/kubeclaw/templates/_helpers.tpl kubeclaw.istioBaseUrlEnv
const ISTIO_BASE_URL_ENV: Array<{ name: string; value: string }> = [
  { name: 'OPENAI_BASE_URL', value: 'http://api.openai.com' },
  { name: 'ANTHROPIC_BASE_URL', value: 'http://api.anthropic.com' },
  { name: 'OPENROUTER_BASE_URL', value: 'http://openrouter.ai' },
];

const REDIS_ENV_BLOCK = `            - name: REDIS_URL
              value: redis://kubeclaw-redis:6379
            - name: REDIS_USERNAME
              value: channel
            - name: REDIS_ADMIN_PASSWORD
              valueFrom:
                secretKeyRef:
                  name: kubeclaw-redis
                  key: channel-password`;

const TARGET_INDENT = '            '; // 12 spaces (under <probe>: at 10)
const PROBE_INDENT = '          '; // 10 spaces (container-level)
const CONTAINER_ITEM_INDENT = '        '; // 8 spaces (containers:/volumes: list items)

function renderEnvEntry(name: string, value: string): string {
  return `            - name: ${name}\n              value: ${JSON.stringify(value)}`;
}

function renderProbeTarget(
  probe: ProbeConfig | undefined,
  healthPath: string | undefined,
  containerPort: number,
): string {
  const port = probe?.port ?? containerPort;
  // The deleted capability-pods.yaml used an unconditional tcpSocket probe
  // for every Helm-declared cluster capability — it had no way to know
  // whether the image serves /health. Builders that pass an explicit
  // healthPath (rag/transcription/mcp) have always relied on httpGet here
  // and must keep doing so. So the tcp default only kicks in for a truly
  // bare spec (no probe, no healthPath) — the exact shape the deleted
  // template covered. Do not flatten this back to a single default: a bare
  // Helm cluster capability without a /health endpoint will crashloop under
  // httpGet (readiness never succeeds, liveness kills it in a loop) with a
  // green `helm template`.
  const bareSpec = probe === undefined && healthPath === undefined;
  const type = probe?.type ?? (bareSpec ? 'tcp' : 'http');
  if (type === 'tcp') {
    return `${TARGET_INDENT}tcpSocket:\n${TARGET_INDENT}  port: ${port}`;
  }
  const path = probe?.path ?? healthPath ?? '/health';
  return `${TARGET_INDENT}httpGet:\n${TARGET_INDENT}  path: ${path}\n${TARGET_INDENT}  port: ${port}`;
}

function renderTiming(
  probe: ProbeConfig | undefined,
  fallback: { initialDelaySeconds: number; periodSeconds: number },
): string {
  const lines = [
    `${TARGET_INDENT}initialDelaySeconds: ${probe?.initialDelaySeconds ?? fallback.initialDelaySeconds}`,
    `${TARGET_INDENT}periodSeconds: ${probe?.periodSeconds ?? fallback.periodSeconds}`,
  ];
  if (probe?.failureThreshold !== undefined)
    lines.push(`${TARGET_INDENT}failureThreshold: ${probe.failureThreshold}`);
  if (probe?.timeoutSeconds !== undefined)
    lines.push(`${TARGET_INDENT}timeoutSeconds: ${probe.timeoutSeconds}`);
  return lines.join('\n');
}

function renderProbes(
  probe: ProbeConfig | undefined,
  healthPath: string | undefined,
  containerPort: number,
): string {
  const target = renderProbeTarget(probe, healthPath, containerPort);
  const readiness =
    `${PROBE_INDENT}readinessProbe:\n${target}\n` +
    renderTiming(probe, { initialDelaySeconds: 5, periodSeconds: 10 });
  const liveness =
    `${PROBE_INDENT}livenessProbe:\n${target}\n` +
    renderTiming(probe, { initialDelaySeconds: 15, periodSeconds: 30 });
  let startup = '';
  if (probe?.startup) {
    const s = probe.startup;
    const t = [
      `${TARGET_INDENT}initialDelaySeconds: ${s.initialDelaySeconds ?? 0}`,
      `${TARGET_INDENT}periodSeconds: ${s.periodSeconds ?? 10}`,
      `${TARGET_INDENT}failureThreshold: ${s.failureThreshold ?? 30}`,
    ].join('\n');
    startup = `\n${PROBE_INDENT}startupProbe:\n${target}\n${t}`;
  }
  return `${readiness}\n${liveness}${startup}`;
}

function renderPodLevel(
  scheduling: CapabilityScheduling | undefined,
  podSecurity: CapabilityPodSecurity | undefined,
): string {
  // Matches capability-pods.yaml:30-32 — every capability pod gets a
  // RuntimeDefault seccomp profile, regardless of other podSecurity fields.
  let out =
    '      securityContext:\n        seccompProfile:\n          type: RuntimeDefault\n';
  if (podSecurity?.fsGroup !== undefined) {
    out += `        fsGroup: ${podSecurity.fsGroup}\n`;
  }
  if (scheduling?.runtimeClassName) {
    out += `      runtimeClassName: ${scheduling.runtimeClassName}\n`;
  }
  if (scheduling?.nodeSelector && Object.keys(scheduling.nodeSelector).length) {
    out += '      nodeSelector:\n';
    for (const [k, v] of Object.entries(scheduling.nodeSelector)) {
      out += `        ${JSON.stringify(k)}: ${JSON.stringify(v)}\n`;
    }
  }
  if (scheduling?.tolerations?.length) {
    out += '      tolerations:\n';
    for (const line of stringify(scheduling.tolerations)
      .trimEnd()
      .split('\n')) {
      out += `        ${line}\n`;
    }
  }
  return out;
}

function renderContainerSecurity(
  ps: CapabilityPodSecurity | undefined,
): string {
  return `          securityContext:
            runAsUser: ${ps?.runAsUser ?? 1000}
            runAsGroup: ${ps?.runAsGroup ?? 1000}
            runAsNonRoot: ${ps?.runAsNonRoot ?? true}
            allowPrivilegeEscalation: false`;
}

// Reindents a yaml.stringify()'d list (one line per item, dash included) so
// it nests correctly under a `containers:`/`volumes:` key at CONTAINER_ITEM_INDENT.
function reindentList(items: unknown): string {
  return stringify(items)
    .trimEnd()
    .split('\n')
    .map((line) => `${CONTAINER_ITEM_INDENT}${line}`)
    .join('\n');
}

export function renderDeploymentAndService(a: CommonRenderArgs): string {
  const isClusterScope = a.scope !== 'group';
  const injectionMode = isClusterScope ? getInjectionMode() : 'off';

  // Defaults match values.yaml's capabilityPod.resources (the static
  // template's fallback when a capability doesn't declare its own),
  // sourced from CAPABILITY_POD_RESOURCES_VALUES (see parseDefaultPodResources).
  const memReq = a.resources?.memoryRequest ?? DEFAULT_POD_RESOURCES.memReq;
  const memLim = a.resources?.memoryLimit ?? DEFAULT_POD_RESOURCES.memLim;
  const cpuReq = a.resources?.cpuRequest ?? DEFAULT_POD_RESOURCES.cpuReq;
  const cpuLim = a.resources?.cpuLimit ?? DEFAULT_POD_RESOURCES.cpuLim;
  const gpuLine = a.resources?.gpu
    ? `\n              nvidia.com/gpu: ${a.resources.gpu}`
    : '';

  // Env order mirrors capability-pods.yaml: Redis IPC vars, then
  // KUBECLAW_CAPABILITY, then operator-supplied env, then credential env.
  const fixedEnvEntries: string[] = [];
  if (isClusterScope) {
    fixedEnvEntries.push(REDIS_ENV_BLOCK);
  }
  if (isClusterScope && a.capabilityName) {
    fixedEnvEntries.push(
      renderEnvEntry('KUBECLAW_CAPABILITY', a.capabilityName),
    );
  }
  const operatorEnvEntries = a.env
    ? Object.entries(a.env).map(([k, v]) => renderEnvEntry(k, v))
    : [];
  const credentialEnvEntries: string[] = [];
  if (injectionMode === 'sidecar') {
    // credentialSidecarEnv sets HTTPS_PROXY regardless of auditOnly so the
    // sidecar observes traffic even in audit-only mode (see capability-pods.yaml).
    credentialEnvEntries.push(
      ...workloadEnvForSidecar({ port: CREDENTIAL_SIDECAR_PORT }).map((e) =>
        renderEnvEntry(e.name, e.value),
      ),
    );
  } else if (injectionMode === 'istio') {
    credentialEnvEntries.push(
      ...ISTIO_BASE_URL_ENV.map((e) => renderEnvEntry(e.name, e.value)),
    );
  }
  const envBlock = [
    ...fixedEnvEntries,
    ...operatorEnvEntries,
    ...credentialEnvEntries,
  ].join('\n');

  const envFromBlock = a.envFromSecrets?.length
    ? `          envFrom:\n` +
      a.envFromSecrets
        .map((s) => `            - secretRef:\n                name: ${s}`)
        .join('\n') +
      '\n'
    : '';

  const commandBlock = a.command
    ? `          command: ${JSON.stringify(a.command)}\n`
    : '';
  const argsBlock = a.args ? `          args: ${JSON.stringify(a.args)}\n` : '';

  const metricsContainerPort = isClusterScope
    ? `\n            - containerPort: ${METRICS_PORT}\n              name: metrics`
    : '';
  const metricsServicePort = isClusterScope
    ? `\n    - name: metrics\n      port: ${METRICS_PORT}\n      targetPort: metrics\n      protocol: TCP`
    : '';

  const volumeMounts = a.storage
    ? `          volumeMounts:
            - name: data
              mountPath: ${a.storage.mountPath}
`
    : '';

  const capabilityLabel = a.capabilityName
    ? `\n        kubeclaw/capability: ${a.capabilityName}`
    : '';

  // NOTE on naming: today's serviceaccounts.yaml still creates
  // kubeclaw-capability-<name> (the static template's scheme). Task C3
  // (deleting capability-pods.yaml) is planned to rename that SA to
  // kubeclaw-cap-<name> so it matches deploymentName() — see
  // task-C3-brief.md. We deliberately target THAT future name (== a.name,
  // already deploymentName()-prefixed) rather than today's, so C3 doesn't
  // also need to touch this file. This does mean a capability declared with
  // credentialInjection.mode != "off" will fail to schedule (missing SA)
  // until C3 lands — acceptable on a branch that isn't deployed standalone
  // (see progress.md's C1->C3 ordering hazard), but flag it if that changes.
  // Group-scoped capabilities use their own credentialing model instead —
  // gated by the credentialsFrom: 'none' | 'secret' field (types.ts), not by
  // any pod annotation. (reconciler.ts's applySpec() calls buildYaml()/
  // applyYamlToK8s() directly; no kubeclaw.io/owner-group annotation is ever
  // injected on the capabilities builder path — that annotation is stamped
  // only by job-runner.ts for tool jobs.)
  const serviceAccountBlock =
    isClusterScope && a.capabilityName && injectionMode !== 'off'
      ? `      serviceAccountName: ${a.name}\n`
      : '';

  const wantsSidecarContainer = injectionMode === 'sidecar';
  const sidecarContainerBlock = wantsSidecarContainer
    ? reindentList([
        sidecarContainerSpec({
          image: CREDENTIAL_SIDECAR_IMAGE,
          port: CREDENTIAL_SIDECAR_PORT,
        }),
      ]) + '\n'
    : '';

  const volumeItems: string[] = [];
  if (a.storage) {
    volumeItems.push(
      `${CONTAINER_ITEM_INDENT}- name: data\n          persistentVolumeClaim:\n            claimName: ${a.name}-data`,
    );
  }
  if (wantsSidecarContainer) {
    volumeItems.push(reindentList(sidecarVolumes()));
  }
  const volumes = volumeItems.length
    ? `      volumes:\n${volumeItems.join('\n')}\n`
    : '';

  const pvc = a.storage
    ? `---
apiVersion: v1
kind: PersistentVolumeClaim
metadata:
  name: ${a.name}-data
  namespace: ${a.namespace}
  labels:
    app: ${a.name}
    kubeclaw-component: ${a.component}
spec:
  accessModes: [ReadWriteOnce]
  resources:
    requests:
      storage: ${a.storage.sizeGi}Gi
`
    : '';

  return `apiVersion: apps/v1
kind: Deployment
metadata:
  name: ${a.name}
  namespace: ${a.namespace}
  labels:
    app: ${a.name}
    kubeclaw-component: ${a.component}
spec:
  replicas: 1
  selector:
    matchLabels:
      app: ${a.name}
  template:
    metadata:
      labels:
        app: ${a.name}
        kubeclaw-component: ${a.component}${capabilityLabel}
    spec:
      automountServiceAccountToken: false
${serviceAccountBlock}${renderPodLevel(a.scheduling, a.podSecurity)}      containers:
        - name: ${a.component}
          image: ${a.image}
          imagePullPolicy: IfNotPresent
${commandBlock}${argsBlock}          ports:
            - containerPort: ${a.port}
              name: http${metricsContainerPort}
${envBlock ? `          env:\n${envBlock}\n` : ''}${envFromBlock}          resources:
            requests:
              memory: ${memReq}
              cpu: ${cpuReq}${gpuLine}
            limits:
              memory: ${memLim}
              cpu: ${cpuLim}${gpuLine}
${volumeMounts}${renderProbes(a.probe, a.healthPath, a.port)}
${renderContainerSecurity(a.podSecurity)}
${sidecarContainerBlock}${volumes}---
apiVersion: v1
kind: Service
metadata:
  name: ${a.name}
  namespace: ${a.namespace}
  labels:
    app: ${a.name}
    kubeclaw-component: ${a.component}
spec:
  type: ClusterIP
  selector:
    app: ${a.name}
  ports:
    - name: http
      port: ${a.port}
      targetPort: http
      protocol: TCP${metricsServicePort}
${pvc}`;
}

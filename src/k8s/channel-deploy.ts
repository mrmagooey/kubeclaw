/**
 * Deploys a channel instance as a steady-state Deployment straight from its
 * manifest image (Task 7's image-based `ChannelManifestEntry`). Replaces the
 * bootstrap-era `processCommitChannelConfig` builder (ipc-redis-bootstrap.ts,
 * deleted in Task 8): no runtime PVC, no `npm ci`, no hostMode branching —
 * every channel pod is a host now, so the env/volumes that used to be
 * conditional on `channel-runner` mode are unconditional here.
 */

import * as k8s from '@kubernetes/client-node';

import type { ChannelManifestEntry } from '../channel-manifests/reconciler.js';
import { assertChannelImageAllowed } from '../config.js';
import { logger } from '../logger.js';

const GROUPS_PVC_GI = 2;
const STORE_PVC_GI = 1;
const SESSIONS_PVC_GI = 1;

export interface ChannelDeployDeps {
  /** Create or update a K8s Secret holding the channel's credentials. */
  createSecret(name: string, data: Record<string, string>): Promise<void>;
  /** Create a PVC (idempotent; NotFound-create, AlreadyExists-ignore). */
  createPvc(name: string, sizeGi: number): Promise<void>;
  /** Create or replace a K8s Deployment. */
  createDeployment(body: k8s.V1Deployment): Promise<void>;
  /** Create or replace a K8s Service. */
  createService(body: k8s.V1Service): Promise<void>;
  /** Create or replace a K8s NetworkPolicy. */
  createNetworkPolicy(body: k8s.V1NetworkPolicy): Promise<void>;
}

type EnvEntry = {
  name: string;
  value?: string;
  valueFrom?: {
    secretKeyRef: { name: string; key: string; optional?: boolean };
  };
};

const passEnv = (k: string): EnvEntry[] =>
  process.env[k] !== undefined ? [{ name: k, value: process.env[k] }] : [];

/**
 * Build the steady-state channel Deployment spec for `instanceName`, running
 * `manifest.image` directly — no init container, no runtime PVC. The image
 * IS the channel.
 */
export function buildChannelDeployment(args: {
  instanceName: string;
  manifest: ChannelManifestEntry;
  namespace: string;
  version: string;
}): k8s.V1Deployment {
  const { instanceName, manifest, namespace, version } = args;
  const { channel_type: channelType, httpPort, sidecar } = manifest;
  const appLabel = `kubeclaw-channel-${instanceName}`;
  const secretName = `kubeclaw-channel-${instanceName}-credentials`;

  const sidecarApiUrlEnv: EnvEntry[] = sidecar?.apiUrlEnv
    ? [{ name: sidecar.apiUrlEnv, value: `http://localhost:${sidecar.port}` }]
    : [];

  const sidecarContainer: k8s.V1Container | null = sidecar
    ? {
        name: `${channelType}-backend`,
        image: sidecar.image,
        ports: [{ containerPort: sidecar.port }],
        env: sidecar.env ?? [],
        securityContext: {
          allowPrivilegeEscalation: false,
          // The third-party backend needs a writable root FS for its runtime;
          // durable data lives on the session PVC (auxsession mount).
          readOnlyRootFilesystem: false,
          // runAsNonRoot/runAsUser: opt-in via sidecar.runAsUser. When set,
          // enforce non-root with the given UID; when absent, the image's own
          // USER directive applies (no forced UID).
          ...(sidecar.runAsUser !== undefined
            ? { runAsUser: sidecar.runAsUser, runAsNonRoot: true }
            : {}),
          capabilities: { drop: ['ALL'] },
          seccompProfile: { type: 'RuntimeDefault' },
        },
        ...(sidecar.healthPath
          ? {
              readinessProbe: {
                httpGet: { path: sidecar.healthPath, port: sidecar.port },
                initialDelaySeconds: 5,
                periodSeconds: 10,
              },
              livenessProbe: {
                httpGet: { path: sidecar.healthPath, port: sidecar.port },
                initialDelaySeconds: 15,
                periodSeconds: 30,
              },
            }
          : {}),
        volumeMounts: [
          {
            name: 'auxsession',
            mountPath: sidecar.sessionMountPath,
            readOnly: false,
          },
        ],
      }
    : null;

  return {
    apiVersion: 'apps/v1',
    kind: 'Deployment',
    metadata: {
      name: appLabel,
      // Intentional: deps.createDeployment (admin-shell.ts's ChannelDeployDeps
      // impl) always passes the same `namespace` to the create call, so this
      // is redundant with — not in conflict with — the request namespace.
      namespace,
      labels: {
        app: appLabel,
        'kubeclaw/channel': instanceName,
        'kubeclaw.io/role': 'channel',
      },
    },
    spec: {
      replicas: 1,
      selector: { matchLabels: { app: appLabel } },
      template: {
        metadata: {
          labels: {
            app: appLabel,
            'kubeclaw/channel': instanceName,
            'kubeclaw.io/role': 'channel',
          },
        },
        spec: {
          automountServiceAccountToken: false,
          // fsGroup: 1000 makes the groups/store/sessions PVCs (and the
          // sidecar's session PVC) writable by the non-root channel user.
          securityContext: { fsGroup: 1000 },
          containers: [
            {
              name: 'channel',
              image: manifest.image,
              imagePullPolicy: 'IfNotPresent',
              securityContext: {
                runAsUser: 1000,
                runAsGroup: 1000,
                runAsNonRoot: true,
                allowPrivilegeEscalation: false,
                capabilities: { drop: ['ALL'] },
                seccompProfile: { type: 'RuntimeDefault' },
              },
              env: [
                { name: 'KUBECLAW_CHANNEL', value: instanceName },
                { name: 'KUBECLAW_CHANNEL_TYPE', value: channelType },
                {
                  name: 'REDIS_URL',
                  value: process.env.REDIS_URL || 'redis://kubeclaw-redis:6379',
                },
                { name: 'KUBECLAW_MODE', value: 'channel' },
                { name: 'KUBECLAW_VERSION', value: version },
                // Restricted Redis ACL identity + channel password (NOT admin).
                { name: 'REDIS_USERNAME', value: 'channel' },
                {
                  name: 'REDIS_ADMIN_PASSWORD',
                  valueFrom: {
                    secretKeyRef: {
                      name: 'kubeclaw-redis',
                      key: 'channel-password',
                    },
                  },
                },
                // LLM provider config via secretKeyRef (optional in some modes).
                {
                  name: 'OPENAI_API_KEY',
                  valueFrom: {
                    secretKeyRef: {
                      name: 'kubeclaw-secrets',
                      key: 'openai-api-key',
                      optional: true,
                    },
                  },
                },
                {
                  name: 'OPENAI_BASE_URL',
                  valueFrom: {
                    secretKeyRef: {
                      name: 'kubeclaw-secrets',
                      key: 'openai-base-url',
                      optional: true,
                    },
                  },
                },
                {
                  name: 'DIRECT_LLM_MODEL',
                  valueFrom: {
                    secretKeyRef: {
                      name: 'kubeclaw-secrets',
                      key: 'direct-llm-model',
                      optional: true,
                    },
                  },
                },
                ...passEnv('TOOL_JOBS_PRUNE_INTERVAL_MS'),
                ...passEnv('TOOL_JOBS_RETENTION_DAYS'),
                // Inject backend URL into channel container when sidecar has apiUrlEnv set
                ...sidecarApiUrlEnv,
              ],
              envFrom: [{ secretRef: { name: secretName } }],
              ...(httpPort != null
                ? {
                    ports: [
                      { name: 'http', containerPort: httpPort },
                      { name: 'health', containerPort: 9090 },
                    ],
                    livenessProbe: {
                      httpGet: { path: '/liveness', port: 'health' },
                      initialDelaySeconds: 15,
                      periodSeconds: 30,
                      failureThreshold: 3,
                      timeoutSeconds: 5,
                    },
                    readinessProbe: {
                      httpGet: { path: '/readyz', port: 'http' },
                      initialDelaySeconds: 5,
                      periodSeconds: 10,
                      failureThreshold: 3,
                      timeoutSeconds: 5,
                    },
                  }
                : {}),
              volumeMounts: [
                { name: 'groups', mountPath: '/app/groups' },
                { name: 'store', mountPath: '/app/store' },
                { name: 'sessions', mountPath: '/data/sessions' },
                {
                  name: 'specialists-catalog',
                  mountPath: '/etc/kubeclaw/specialists',
                  readOnly: true,
                },
                {
                  name: 'tools-catalog',
                  mountPath: '/etc/kubeclaw/tools',
                  readOnly: true,
                },
              ],
            },
            ...(sidecarContainer ? [sidecarContainer] : []),
          ],
          volumes: [
            {
              name: 'groups',
              persistentVolumeClaim: {
                claimName: `kubeclaw-channel-${instanceName}-groups`,
              },
            },
            {
              name: 'store',
              persistentVolumeClaim: {
                claimName: `kubeclaw-channel-${instanceName}-store`,
              },
            },
            {
              name: 'sessions',
              persistentVolumeClaim: {
                claimName: `kubeclaw-channel-${instanceName}-sessions`,
              },
            },
            {
              name: 'specialists-catalog',
              configMap: { name: 'kubeclaw-specialists' },
            },
            { name: 'tools-catalog', configMap: { name: 'kubeclaw-tools' } },
            ...(sidecar
              ? [
                  {
                    name: 'auxsession',
                    persistentVolumeClaim: {
                      claimName: `kubeclaw-channel-${instanceName}-auxsession`,
                    },
                  },
                ]
              : []),
          ],
        },
      },
    },
  };
}

/**
 * Deploy a channel instance end-to-end: credentials Secret, groups/store/
 * sessions PVCs (+ aux-session PVC for a sidecar), the Deployment, and the
 * Service/NetworkPolicies an HTTP-exposed or sidecar-egress channel needs.
 */
export async function deployChannel(
  args: {
    instanceName: string;
    manifest: ChannelManifestEntry;
    credentials: Record<string, string>;
    namespace: string;
    version: string;
  },
  deps: ChannelDeployDeps,
): Promise<void> {
  const { instanceName, manifest, credentials, namespace, version } = args;

  assertChannelImageAllowed(manifest.image);

  const secretName = `kubeclaw-channel-${instanceName}-credentials`;
  await deps.createSecret(secretName, credentials);

  await deps.createPvc(
    `kubeclaw-channel-${instanceName}-groups`,
    GROUPS_PVC_GI,
  );
  await deps.createPvc(`kubeclaw-channel-${instanceName}-store`, STORE_PVC_GI);
  await deps.createPvc(
    `kubeclaw-channel-${instanceName}-sessions`,
    SESSIONS_PVC_GI,
  );
  if (manifest.sidecar) {
    await deps.createPvc(
      `kubeclaw-channel-${instanceName}-auxsession`,
      manifest.sidecar.sessionStorageGi,
    );
  }

  const deployment = buildChannelDeployment({
    instanceName,
    manifest,
    namespace,
    version,
  });
  await deps.createDeployment(deployment);
  logger.info(
    { instanceName, image: manifest.image },
    'deployChannel: Deployment created',
  );

  if (manifest.httpPort != null) {
    await deps.createService({
      apiVersion: 'v1',
      kind: 'Service',
      metadata: {
        name: `kubeclaw-channel-${instanceName}`,
        labels: { app: `kubeclaw-channel-${instanceName}` },
      },
      spec: {
        type: 'ClusterIP',
        selector: { app: `kubeclaw-channel-${instanceName}` },
        ports: [
          {
            name: 'http',
            port: 80,
            targetPort: 'http' as any,
            protocol: 'TCP',
          },
        ],
      },
    });
    logger.info({ instanceName }, 'deployChannel: Service created');

    await deps.createNetworkPolicy({
      apiVersion: 'networking.k8s.io/v1',
      kind: 'NetworkPolicy',
      metadata: { name: `kubeclaw-channel-${instanceName}-ingress` },
      spec: {
        podSelector: {
          matchLabels: { app: `kubeclaw-channel-${instanceName}` },
        },
        policyTypes: ['Ingress'],
        ingress: [
          {
            _from: [],
            ports: [{ protocol: 'TCP', port: manifest.httpPort as any }],
          },
        ],
      },
    });
    logger.info(
      { instanceName },
      'deployChannel: ingress NetworkPolicy created',
    );
  }

  if (
    manifest.sidecar?.egressPorts &&
    manifest.sidecar.egressPorts.length > 0
  ) {
    await deps.createNetworkPolicy({
      apiVersion: 'networking.k8s.io/v1',
      kind: 'NetworkPolicy',
      metadata: { name: `kubeclaw-channel-${instanceName}-sidecar-egress` },
      spec: {
        podSelector: {
          matchLabels: { app: `kubeclaw-channel-${instanceName}` },
        },
        policyTypes: ['Egress'],
        egress: manifest.sidecar.egressPorts.map((port) => ({
          to: [],
          ports: [{ protocol: 'TCP', port: port as any }],
        })),
      },
    });
    logger.info(
      { instanceName, egressPorts: manifest.sidecar.egressPorts },
      'deployChannel: sidecar-egress NetworkPolicy created',
    );
  }
}

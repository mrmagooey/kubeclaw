import http from 'http';
import fs from 'fs';
import { fileURLToPath } from 'node:url';
import { logger } from '../logger.js';
import {
  KubeConfig,
  CoreV1Api,
  AuthenticationV1Api,
  V1TokenReview,
  V1Pod,
  V1Secret,
  makeInformer,
  ADD,
  UPDATE,
  DELETE,
} from '@kubernetes/client-node';
import { loadBrokerConfig } from './config.js';
import { Resolver } from './resolver.js';
import { IdentityVerifier } from './identity.js';
import { K8sSecretSource } from './k8s-secret-source.js';
import { PodInformer } from './pod-informer.js';
import { PinoAudit } from './audit.js';
import { handleExtAuthz } from './ext-authz.js';
import { Registry } from 'prom-client';
import { createMetrics } from './metrics.js';

const CONFIG_PATH =
  process.env.BROKER_CONFIG_PATH ?? '/etc/credential-broker/config.yaml';
const PORT = parseInt(process.env.BROKER_PORT ?? '8080', 10);
const NAMESPACE =
  process.env.BROKER_NAMESPACE ?? process.env.KUBECLAW_NAMESPACE ?? 'kubeclaw';
const AUDIENCE = process.env.BROKER_AUDIENCE ?? 'kubeclaw-credential-broker';
const SECRET_TTL_MS = parseInt(process.env.BROKER_SECRET_TTL_MS ?? '60000', 10);
const AUDIT_ONLY = process.env.BROKER_AUDIT_ONLY === 'true';
const METRICS_PORT = parseInt(process.env.BROKER_METRICS_PORT ?? '9090', 10);

/** Label selector for per-group credential Secrets. */
const GROUP_SECRETS_LABEL_SELECTOR = 'kubeclaw.io/group-secrets=true';

export interface ReloadCallbackOpts {
  configPath: string;
  setResolver: (r: Resolver) => void;
  groupSource: K8sSecretSource;
  operatorSecretReader: (catalogId: string) => Promise<string | null>;
  metrics: ReturnType<typeof createMetrics>;
}

/**
 * Build the watchFile callback that hot-reloads the broker config.
 *
 * Extracted so unit and integration tests can drive the reload path
 * without spinning up a full HTTP server or a real K8s cluster.
 */
export function makeReloadCallback(opts: ReloadCallbackOpts): () => void {
  return () => {
    try {
      const next = loadConfigOrThrow(opts.configPath);
      opts.setResolver(
        new Resolver({
          mappings: next.mappings,
          catalog: next.catalog,
          groupSource: opts.groupSource,
          operatorSecretReader: opts.operatorSecretReader,
        }),
      );
      logger.info({ count: next.mappings.length }, 'broker config reloaded');
      opts.metrics.recordConfigReload({ result: 'success' });
    } catch (e) {
      logger.error({ err: e }, 'failed to reload broker config');
      opts.metrics.recordConfigReload({ result: 'failure' });
    }
  };
}

export function loadConfigOrThrow(path: string) {
  let text: string;
  try {
    text = fs.readFileSync(path, 'utf8');
  } catch (err) {
    throw new Error(
      `broker config not readable at ${path}: ${(err as Error).message}`,
      { cause: err },
    );
  }
  try {
    return loadBrokerConfig(text);
  } catch (err) {
    throw new Error(
      `invalid broker config at ${path}: ${(err as Error).message}`,
      { cause: err },
    );
  }
}

export async function startBroker(): Promise<http.Server> {
  const config = loadConfigOrThrow(CONFIG_PATH);
  const metricsRegistry = new Registry();
  const metrics = createMetrics(metricsRegistry);
  logger.info(
    { auditOnly: AUDIT_ONLY, port: PORT, configPath: CONFIG_PATH },
    'credential broker starting',
  );

  const kc = new KubeConfig();
  kc.loadFromCluster();
  const coreApi = kc.makeApiClient(CoreV1Api);
  const authApi = kc.makeApiClient(AuthenticationV1Api);

  // ─── PodInformer: in-memory pod cache for istio owner-group IP-lookup ───────
  const podInformer = new PodInformer();

  const k8sPodInformer = makeInformer<V1Pod>(
    kc,
    `/api/v1/namespaces/${NAMESPACE}/pods`,
    () => coreApi.listNamespacedPod({ namespace: NAMESPACE }).then((r) => r),
  );

  const handlePodUpsert = (pod: V1Pod) => {
    const uid = pod.metadata?.uid;
    const podIP = pod.status?.podIP;
    if (!uid || !podIP) return;
    podInformer.upsert({
      uid,
      name: pod.metadata?.name ?? '',
      podIP,
      terminating: pod.metadata?.deletionTimestamp != null,
      annotations: (pod.metadata?.annotations as Record<string, string>) ?? {},
    });
  };

  k8sPodInformer.on(ADD, handlePodUpsert);
  k8sPodInformer.on(UPDATE, handlePodUpsert);
  k8sPodInformer.on(DELETE, (pod: V1Pod) => {
    const uid = pod.metadata?.uid;
    if (uid) podInformer.delete(uid);
  });
  k8sPodInformer.on('error', (err: unknown) => {
    logger.warn({ err }, 'pod informer error — will reconnect');
  });

  // Non-blocking; makeInformer reconnects automatically on watch errors.
  k8sPodInformer.start().catch((err: unknown) => {
    logger.error({ err }, 'pod informer failed to start');
  });

  // ─── K8sSecretSource: legacy operator-secret read + per-group group-creds cache ───
  const secretSource = new K8sSecretSource({
    readSecret: async (name) => {
      const res = await coreApi.readNamespacedSecret({
        name,
        namespace: NAMESPACE,
      });
      return {
        metadata: {
          name: res.metadata?.name,
          labels: res.metadata?.labels as Record<string, string> | undefined,
        },
        data: res.data ?? {},
      };
    },
    cacheTtlMs: SECRET_TTL_MS,
  });

  // ─── Group-secrets watcher: keeps K8sSecretSource in sync with per-group Secrets ──
  const k8sSecretInformer = makeInformer<V1Secret>(
    kc,
    `/api/v1/namespaces/${NAMESPACE}/secrets`,
    () =>
      coreApi
        .listNamespacedSecret({
          namespace: NAMESPACE,
          labelSelector: GROUP_SECRETS_LABEL_SELECTOR,
        })
        .then((r) => r),
    GROUP_SECRETS_LABEL_SELECTOR,
  );

  const makeSecretHandler =
    (type: 'ADDED' | 'MODIFIED' | 'DELETED') => (secret: V1Secret) => {
      secretSource.applyGroupSecretEvent({
        type,
        secret: {
          metadata: {
            name: secret.metadata?.name,
            labels: secret.metadata?.labels as
              | Record<string, string>
              | undefined,
          },
          data: secret.data ?? {},
        },
      });
    };

  k8sSecretInformer.on(ADD, makeSecretHandler('ADDED'));
  k8sSecretInformer.on(UPDATE, makeSecretHandler('MODIFIED'));
  k8sSecretInformer.on(DELETE, makeSecretHandler('DELETED'));
  k8sSecretInformer.on('error', (err: unknown) => {
    logger.warn({ err }, 'secret informer error — will reconnect');
  });

  k8sSecretInformer.start().catch((err: unknown) => {
    logger.error({ err }, 'secret informer failed to start');
  });

  // ─── operatorSecretReader: reads kubeclaw-secrets[catalogId] for fallback ───
  const operatorSecretReader = async (
    catalogId: string,
  ): Promise<string | null> => {
    try {
      return await secretSource.read({
        kind: 'Secret',
        name: 'kubeclaw-secrets',
        key: catalogId,
      });
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      if (msg.includes('has no key')) {
        // Key absent in the operator secret — no fallback available.
        return null;
      }
      throw err;
    }
  };

  let resolver = new Resolver({
    mappings: config.mappings,
    catalog: config.catalog,
    groupSource: secretSource,
    operatorSecretReader,
  });

  const reloadCallback = makeReloadCallback({
    configPath: CONFIG_PATH,
    setResolver: (r) => {
      resolver = r;
    },
    groupSource: secretSource,
    operatorSecretReader,
    metrics,
  });

  // Kubernetes ConfigMap volumes use a double-symlink structure:
  //   config.yaml → ..data/config.yaml → ..TIMESTAMP/config.yaml
  // When the ConfigMap is updated, Kubernetes atomically replaces the ..data
  // symlink; the config.yaml symlink target never changes.  fs.watchFile()
  // and fs.watch() both rely on inotify/lstat() on the symlink itself, which
  // never changes, so they miss every ConfigMap update.
  //
  // The reliable approach is to poll with fs.stat() (not lstat) which follows
  // symlinks and detects the new target file's mtime change.
  //
  // WATCH_INTERVAL_MS controls the stat-poll frequency; the default 5 s is
  // fast enough for operator/test use while keeping CPU cost negligible.
  {
    const WATCH_INTERVAL_MS = parseInt(
      process.env.BROKER_CONFIG_WATCH_INTERVAL_MS ?? '5000',
      10,
    );
    let lastMtimeMs = 0;
    try {
      lastMtimeMs = fs.statSync(CONFIG_PATH).mtimeMs;
    } catch {
      // If the file doesn't exist yet, we'll catch it on the next poll.
    }

    setInterval(() => {
      try {
        const { mtimeMs } = fs.statSync(CONFIG_PATH);
        if (mtimeMs !== lastMtimeMs) {
          lastMtimeMs = mtimeMs;
          reloadCallback();
        }
      } catch (err) {
        // File temporarily missing during a ConfigMap update — ignore.
        logger.warn({ err }, 'config stat failed during poll — will retry');
      }
    }, WATCH_INTERVAL_MS);

    logger.info(
      { configPath: CONFIG_PATH, intervalMs: WATCH_INTERVAL_MS },
      'polling config file for changes (stat-based, follows symlinks)',
    );
  }

  const identityVerifier = new IdentityVerifier({
    createTokenReview: async (token, audiences) => {
      const review: V1TokenReview = { spec: { token, audiences } };
      const res = await authApi.createTokenReview({ body: review });
      const s = res.status ?? {};
      return {
        status: {
          authenticated: s.authenticated ?? false,
          user: s.user
            ? {
                username: s.user.username,
                extra: s.user.extra as Record<string, string[]> | undefined,
              }
            : undefined,
          error: s.error,
        },
      };
    },
    audience: AUDIENCE,
    namespace: NAMESPACE,
    podInformer,
  });

  const audit = new PinoAudit();

  const authzServer = http.createServer((req, res) => {
    // Envoy ext_authz appends the original request path to path_prefix (/authz),
    // so the auth request URL may be /authz, /authz/some/path, etc.
    // Accept any POST whose URL starts with /authz.
    if (req.method !== 'POST' || !req.url?.startsWith('/authz')) {
      res.writeHead(404).end();
      return;
    }

    // Extract source IP from the TCP connection (populated by Envoy for ext_authz).
    // Strip IPv4-mapped IPv6 prefix (::ffff:) if present.
    const rawAddr = req.socket.remoteAddress ?? '';
    const sourceIP = rawAddr.replace(/^::ffff:/, '') || undefined;

    handleExtAuthz(
      {
        authorization: req.headers['authorization'] as string | undefined,
        'x-forwarded-authority': req.headers['x-forwarded-authority'] as
          | string
          | undefined,
        'x-forwarded-client-cert': req.headers['x-forwarded-client-cert'] as
          | string
          | undefined,
        sourceIP,
      },
      {
        resolver,
        identityVerifier,
        secretSource,
        audit,
        auditOnly: AUDIT_ONLY,
        metrics,
      },
    )
      .then((out) => {
        for (const [k, v] of Object.entries(out.headers)) res.setHeader(k, v);
        res.writeHead(out.status).end();
      })
      .catch((err) => {
        logger.error({ err }, 'authz handler crashed');
        res.writeHead(500).end();
      });
  });

  const metricsServer = http.createServer(async (req, res) => {
    if (req.url !== '/metrics') {
      res.writeHead(404).end();
      return;
    }
    try {
      const body = await metricsRegistry.metrics();
      res.setHeader('Content-Type', metricsRegistry.contentType);
      res.writeHead(200).end(body);
    } catch (err) {
      logger.error({ err }, 'metrics handler crashed');
      res.writeHead(500).end();
    }
  });

  await new Promise<void>((resolve) => {
    authzServer.listen(PORT, () => {
      logger.info({ port: PORT }, 'credential broker authz listening');
      resolve();
    });
  });

  await new Promise<void>((resolve) => {
    metricsServer.listen(METRICS_PORT, () => {
      logger.info(
        { port: METRICS_PORT },
        'credential broker metrics listening',
      );
      resolve();
    });
  });

  return authzServer;
}

// NO direct-run self-start guard here, deliberately.
//
// This module is never a bundle root: esbuild inlines it into dist/index.js
// (see scripts/bundle-entrypoints.mjs), which made `import.meta.url` equal to
// process.argv[1] and fired the old guard inside the orchestrator bundle. That
// started the broker twice in one process -- the second startBroker() died on
// `EADDRINUSE :::8080` and the pod crash-looped, so every credential-* e2e file
// timed out waiting for a rollout that could never succeed.
//
// A filename-based guard (the fix used in src/admin-shell.ts) cannot work here:
// this file is also named index.ts, so it is indistinguishable from the
// orchestrator entrypoint by basename alone.
//
// startBroker() therefore has exactly ONE caller: the KUBECLAW_MODE dispatch in
// src/index.ts. `npm run broker:dev` goes through that same entrypoint, so the
// dev path matches production. Adding a self-start here would reintroduce the
// double-start. Guarded by src/credential-broker/no-self-start.test.ts.

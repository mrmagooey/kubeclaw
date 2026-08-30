import type { CapabilitySpec } from '../capabilities/types.js';
import type { PerGroupK8sClient } from './k8s-client.js';
import { getScope } from './types.js';
import { listAllInstances, setReplicas } from './db.js';
import {
  cacheSchemas,
  getCachedSchemas,
  type McpToolSchema,
} from './schema-cache.js';
import { logger } from '../logger.js';

const DEFAULT_SCRAPE_TIMEOUT_MS = 30_000;
const MAX_RETRIES = 3;

/**
 * Performs an HTTP MCP tools/list against the given endpoint URL and returns
 * the schemas. Pulled out as a callable for tests; production wires this to
 * the real @modelcontextprotocol/sdk client (see Task 10).
 */
export type CallToolsListFn = (endpointUrl: string) => Promise<McpToolSchema[]>;

export interface ScrapeArgs {
  client: PerGroupK8sClient;
  namespace: string;
  specs: CapabilitySpec[];
  callToolsList: CallToolsListFn;
  scrapeTimeoutMs?: number;
  /** In-memory failure counter, keyed by `${capability}|${image}`. */
  failureState?: { failures: Map<string, number> };
}

export async function scrapeMissingSchemas(args: ScrapeArgs): Promise<void> {
  const failures = args.failureState?.failures ?? new Map<string, number>();
  const groupSpecs = args.specs.filter((s) => getScope(s) === 'group');
  const allInstances = listAllInstances();

  for (const spec of groupSpecs) {
    const key = `${spec.name}|${spec.image}`;
    if (getCachedSchemas(spec.name, spec.image) !== null) continue;
    if ((failures.get(key) ?? 0) >= MAX_RETRIES) continue;

    const instance = allInstances.find((i) => i.capabilityName === spec.name);
    if (!instance) {
      logger.debug(
        { capability: spec.name },
        'schema_scrape_skipped_no_instance',
      );
      continue;
    }

    const start = Date.now();
    logger.info(
      { capability: spec.name, image: spec.image },
      'schema_scrape_started',
    );

    // Only scale for instances that are currently at zero. A capability that
    // is already running is IN USE: scraping it must not disturb its replica
    // count.
    //
    // This block previously scaled unconditionally to 1 and then, in the
    // finally, unconditionally back to 0. For an instance already at 1 the
    // scale-up was a no-op, `scaleUpDone` still became true, and the finally
    // scaled a live capability to ZERO -- on every 60s scraper tick, ignoring
    // the instance's idle TTL entirely, and without writing the change to
    // SQLite.
    //
    // That is the second actor behind a long-standing e2e failure
    // (per-group-capability-scale-down "deployment with large TTL (86400 s) is
    // NOT scaled down"): the cluster and DB disagreed, and the orchestrator
    // logged only ONE idle scale-down while TWO deployments had changed. The
    // sweeper was innocent; this was the other writer.
    const wasRunning = instance.currentReplicas > 0;

    let scaleUpDone = false;
    try {
      if (!wasRunning) {
        await args.client.patchDeploymentReplicas(
          args.namespace,
          instance.deploymentName,
          1,
        );
        // Record it. This scraper was the ONLY component that changed
        // Deployment replicas without writing SQLite -- scale-down-sweeper.ts
        // and scale-up.ts both call setReplicas. That made the DB and the
        // cluster disagree for the whole scrape window.
        //
        // Measured 2026-08-30 in per-group-capability-scale-down: the DB was
        // entirely correct (short=0 swept, long=1 retained, correct TTLs and
        // deployment names) while the live cluster read short=1, long=0. It
        // also explains why the orchestrator logged exactly ONE
        // per_group_capability_scale_down while TWO Deployments changed: there
        // were always two writers, and only one kept books.
        setReplicas(instance.groupFolder, instance.capabilityName, 1);
        scaleUpDone = true;
      }
      await args.client.waitForReady(
        args.namespace,
        instance.deploymentName,
        args.scrapeTimeoutMs ?? DEFAULT_SCRAPE_TIMEOUT_MS,
      );
      const port = spec.port ?? 3000;
      const endpoint = `http://${instance.serviceName}.${args.namespace}.svc.cluster.local:${port}`;
      const schemas = await args.callToolsList(endpoint);
      cacheSchemas(spec.name, spec.image, schemas);
      logger.info(
        {
          capability: spec.name,
          image: spec.image,
          tool_count: schemas.length,
          duration_ms: Date.now() - start,
        },
        'schema_scrape_completed',
      );
    } catch (err) {
      const attempt = (failures.get(key) ?? 0) + 1;
      failures.set(key, attempt);
      logger.warn(
        {
          err,
          capability: spec.name,
          image: spec.image,
          attempt,
          will_retry: attempt < MAX_RETRIES,
        },
        'schema_scrape_failed',
      );
    } finally {
      // Only undo a scale-up WE performed. Never scale down an instance that
      // was already running when we found it.
      if (scaleUpDone) {
        try {
          await args.client.patchDeploymentReplicas(
            args.namespace,
            instance.deploymentName,
            0,
          );
          setReplicas(instance.groupFolder, instance.capabilityName, 0);
        } catch (err) {
          logger.warn(
            { err, deployment: instance.deploymentName },
            'schema_scrape: scale-down after attempt failed',
          );
        }
      }
    }
  }
}

export interface ScraperLoopHandle {
  stop(): void;
}

const DEFAULT_TICK_INTERVAL_MS = 60_000;

export function startSchemaScraperLoop(
  args: ScrapeArgs & { intervalMs?: number },
): ScraperLoopHandle {
  let stopped = false;
  const state = args.failureState ?? { failures: new Map<string, number>() };
  const intervalMs = args.intervalMs ?? DEFAULT_TICK_INTERVAL_MS;
  const tick = (): void => {
    if (stopped) return;
    void (async () => {
      try {
        await scrapeMissingSchemas({ ...args, failureState: state });
      } catch (err) {
        logger.warn({ err }, 'scrapeMissingSchemas threw');
      }
      if (!stopped) setTimeout(tick, intervalMs);
    })();
  };
  setTimeout(tick, intervalMs);
  return {
    stop() {
      stopped = true;
    },
  };
}

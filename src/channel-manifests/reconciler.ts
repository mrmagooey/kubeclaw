/**
 * Channel Manifests Reconciler — Story 178.
 *
 * Mirrors `src/specialists/reconciler.ts` for the `kubeclaw-channel-manifests`
 * ConfigMap. Merges Helm baseline entries with SQLite admin overrides (admin
 * entry wins on channel_type collision) and applies the result to the live
 * ConfigMap.
 *
 * Task 7 (repo-split): entries carry an OCI `image` reference (plus
 * `jid_prefix`, `httpPort`, `sidecar`) instead of npm package.json/lockfile
 * content.
 */

import { readFileSync, existsSync, readdirSync } from 'fs';
import {
  listChannelManifestOverrides,
  type SidecarSpec,
} from '../skills/orchestrator/channel-manifest-registry.js';
import { logger } from '../logger.js';
import type { ChannelCapabilities } from '../types.js';

// ─── Types ────────────────────────────────────────────────────────────────────

export interface ChannelManifestEntry {
  channel_type: string;
  image: string;
  jid_prefix: string;
  source: 'helm-baseline' | 'admin-registered';
  registered_at: string;
  registered_by: string;
  /** The channel's HTTP port if it serves HTTP traffic (e.g. 4080). Optional — omitted when not set. */
  httpPort?: number;
  /** Optional sidecar container spec. */
  sidecar?: SidecarSpec;
  /**
   * Informational capability flags (see ChannelCapabilities in types.ts). v1:
   * no core code branches on it — the channel host reads the adapter's live
   * `capabilities` object. Passed through so admins/tooling can inspect it.
   */
  capabilities?: ChannelCapabilities;
}

/** Shape of each per-channel-type JSON file in the baseline ConfigMap mount. */
interface BaselineFileContent {
  image: string;
  jidPrefix?: string;
  httpPort?: number;
  sidecar?: SidecarSpec;
  capabilities?: ChannelCapabilities;
}

// ─── Merge ────────────────────────────────────────────────────────────────────

/**
 * Merge Helm baseline entries with admin override entries.
 * Admin entry wins on `channel_type` key collision.
 * Output is sorted by `channel_type`.
 */
export function mergeManifests(
  baseline: ChannelManifestEntry[],
  overrides: ChannelManifestEntry[],
): ChannelManifestEntry[] {
  const byType = new Map<string, ChannelManifestEntry>();
  for (const e of baseline) byType.set(e.channel_type, e);
  for (const e of overrides) byType.set(e.channel_type, e); // override wins
  return [...byType.values()].sort((a, b) =>
    a.channel_type.localeCompare(b.channel_type),
  );
}

// ─── Baseline loader ─────────────────────────────────────────────────────────

const BASELINE_DIR = '/etc/kubeclaw/channel-manifests-baseline';

/**
 * Load Helm-supplied baseline manifests from the mounted ConfigMap directory.
 * Each file is named `<channel_type>.json` and contains a BaselineFileContent.
 * Returns an empty array if the directory does not exist or files cannot be parsed.
 */
export function loadBaselineFromDisk(
  dir = BASELINE_DIR,
): ChannelManifestEntry[] {
  if (!existsSync(dir)) return [];
  let files: string[];
  try {
    files = readdirSync(dir).filter((f) => f.endsWith('.json'));
  } catch (err) {
    logger.warn({ err, dir }, 'channel-manifests baseline dir read failed');
    return [];
  }
  const entries: ChannelManifestEntry[] = [];
  for (const file of files) {
    const channel_type = file.replace(/\.json$/, '');
    try {
      const raw = readFileSync(`${dir}/${file}`, 'utf-8');
      const content = JSON.parse(raw) as BaselineFileContent;
      entries.push({
        channel_type,
        image: content.image,
        jid_prefix: content.jidPrefix ?? `${channel_type}:`,
        source: 'helm-baseline',
        registered_at: new Date(0).toISOString(),
        registered_by: 'helm',
        ...(content.httpPort !== undefined
          ? { httpPort: content.httpPort }
          : {}),
        ...(content.sidecar !== undefined ? { sidecar: content.sidecar } : {}),
        ...(content.capabilities !== undefined
          ? { capabilities: content.capabilities }
          : {}),
      });
    } catch (err) {
      logger.warn(
        { err, file },
        'channel-manifests baseline file parse failed',
      );
    }
  }
  return entries;
}

// ─── Per-type ConfigMap rendering ──────────────────────────────────────────────

/** Minimal shape needed to render a manifest into the per-type ConfigMap value. */
export type RenderableManifest = Pick<
  ChannelManifestEntry,
  | 'channel_type'
  | 'image'
  | 'jid_prefix'
  | 'httpPort'
  | 'sidecar'
  | 'capabilities'
>;

/**
 * Build the live `kubeclaw-channel-manifests` ConfigMap `data` map: one key per
 * channel type (`<channel_type>.json`) whose value is the JSON the orchestrator
 * (and, eventually, the pod-spec builder) reads at deploy time (image, jidPrefix,
 * httpPort, sidecar). Entries missing an image are skipped (nothing to deploy).
 */
export function renderChannelManifestConfigMapData(
  manifests: RenderableManifest[],
): Record<string, string> {
  const data: Record<string, string> = {};
  for (const m of manifests) {
    if (m.image) {
      data[`${m.channel_type}.json`] = JSON.stringify({
        image: m.image,
        jidPrefix: m.jid_prefix,
        ...(m.httpPort !== undefined ? { httpPort: m.httpPort } : {}),
        ...(m.sidecar !== undefined ? { sidecar: m.sidecar } : {}),
        ...(m.capabilities !== undefined
          ? { capabilities: m.capabilities }
          : {}),
      });
    }
  }
  return data;
}

// ─── Reconciler ───────────────────────────────────────────────────────────────

export interface ReconcilerDeps {
  /** Loads the Helm-supplied baseline manifests. */
  baselineLoader: () => ChannelManifestEntry[];
  /** Server-side apply the rendered JSON to the kubeclaw-channel-manifests ConfigMap. */
  configMapApply: (rendered: string) => Promise<void>;
}

export class ChannelManifestReconciler {
  private generation = 0;
  private applyChain: Promise<void> = Promise.resolve();

  constructor(private readonly deps: ReconcilerDeps) {}

  async apply(): Promise<void> {
    // Chain _applyOnce after the previous apply; swallow errors on the chain
    // so a failure does not permanently poison subsequent applies.
    const next = this.applyChain.then(() => this._applyOnce());
    this.applyChain = next.catch(() => {});
    return next;
  }

  private async _applyOnce(): Promise<void> {
    const baseline = this.deps.baselineLoader();
    const rawOverrides = listChannelManifestOverrides();

    // Convert SQLite rows to ChannelManifestEntry shape
    const overrides: ChannelManifestEntry[] = rawOverrides.map((row) => ({
      channel_type: row.channel_type,
      image: row.image,
      jid_prefix: row.jid_prefix,
      source: 'admin-registered' as const,
      registered_at: row.registered_at,
      registered_by: row.registered_by,
      ...(row.http_port !== undefined ? { httpPort: row.http_port } : {}),
      ...(row.sidecar !== undefined ? { sidecar: row.sidecar } : {}),
      ...(row.capabilities !== undefined
        ? { capabilities: row.capabilities }
        : {}),
    }));

    const merged = mergeManifests(baseline, overrides);
    this.generation += 1;
    const rendered = JSON.stringify(
      { version: 1, generation: this.generation, manifests: merged },
      null,
      2,
    );

    try {
      await this.deps.configMapApply(rendered);
      logger.info(
        { generation: this.generation, count: merged.length },
        'channel-manifests ConfigMap applied',
      );
    } catch (err) {
      logger.error({ err }, 'channel-manifests ConfigMap apply failed');
      this.generation -= 1; // do not bump on failure
      throw err;
    }
  }
}

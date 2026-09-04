/**
 * Channel Manifest Registry — Story 178.
 *
 * Stores admin-registered channel manifests in the `channel_manifest_overrides`
 * SQLite table. Mirrors the structure of `specialist-registry.ts` exactly.
 *
 * Task 7 (repo-split): manifests carry an OCI `image` reference (plus
 * `jid_prefix`, `httpPort`, `sidecar`) instead of npm package.json/lockfile
 * content. `assertChannelImageAllowed` gates the image against
 * CHANNEL_IMAGE_ALLOWLIST before it is persisted.
 *
 * TODO (Story 184): unregister_channel_manifest — remove the admin override
 * from SQLite and trigger reconcile, reverting list_channel_manifests to the
 * Helm baseline entry (or nothing if purely admin-registered). Out of scope
 * for Story 178.
 */

import { db, saveDatabase } from '../../db.js';
import { logger } from '../../logger.js';
import { assertChannelImageAllowed } from '../../config.js';
import type { ChannelCapabilities } from '../../types.js';

const CHANNEL_CAPABILITY_KEYS = [
  'typing',
  'groupSync',
  'inboundImages',
  'inboundPdfs',
  'inboundVoice',
  'markdownOutput',
  'outboundMedia',
] as const;

// ─── Types ────────────────────────────────────────────────────────────────────

export type Result<T = Record<string, never>> =
  | ({ ok: true } & T)
  | { ok: false; error: string };

export type ReconcileFn = () => Promise<void>;

export interface SidecarSpec {
  image: string;
  port: number;
  sessionMountPath: string;
  sessionStorageGi: number;
  env?: { name: string; value: string }[];
  healthPath?: string;
  egressPorts?: number[];
  /**
   * The env-var name the channel adapter reads for the backend URL.
   * When set, the orchestrator injects `{ name: apiUrlEnv, value: 'http://localhost:<port>' }`
   * into the CHANNEL container's env, wiring the adapter to the in-pod backend.
   */
  apiUrlEnv?: string;
  /**
   * UID to run the sidecar container as. When set, the securityContext will include
   * `runAsUser: <uid>` and `runAsNonRoot: true`. When absent, neither field is set
   * (the image's own USER directive applies). Must be a positive integer (> 0).
   */
  runAsUser?: number;
}

export interface RegisterArgs {
  channel_type: string;
  image: string;
  jid_prefix?: string;
  httpPort?: number;
  sidecar?: SidecarSpec;
  capabilities?: ChannelCapabilities;
  registered_by: string;
}

export interface OverrideRow {
  channel_type: string;
  image: string;
  jid_prefix: string;
  registered_at: string;
  registered_by: string;
  http_port?: number;
  sidecar?: SidecarSpec;
  capabilities?: ChannelCapabilities;
}

// ─── Register ─────────────────────────────────────────────────────────────────

/**
 * Register (or upsert) a channel manifest override.
 *
 * Validation:
 *  1. channel_type must match /^[a-z][a-z0-9-]*$/
 *  2. image non-empty and permitted by CHANNEL_IMAGE_ALLOWLIST
 *  3. httpPort (if provided) in range 1024..65535
 *  4. sidecar (if provided) has a well-formed shape
 *
 * jid_prefix defaults to `${channel_type}:` when omitted.
 */
export function registerChannelManifest(
  args: RegisterArgs,
  reconcile?: ReconcileFn,
): Result<{
  source: 'admin-registered';
  /** Resolves once the ConfigMap reconcile triggered by this write has finished (or failed, logged). */
  reconciled?: Promise<void>;
}> {
  // 1. channel_type shape
  if (!args.channel_type || !/^[a-z][a-z0-9-]*$/.test(args.channel_type)) {
    return {
      ok: false,
      error: `channel_type must match /^[a-z][a-z0-9-]*$/ (got '${args.channel_type}')`,
    };
  }

  // 2. image required + allowlisted
  if (!args.image) {
    return { ok: false, error: 'image is required' };
  }
  try {
    assertChannelImageAllowed(args.image);
  } catch (err) {
    return { ok: false, error: (err as Error).message };
  }

  const jid_prefix = args.jid_prefix ?? `${args.channel_type}:`;

  // 3. Validate httpPort (if provided)
  if (args.httpPort !== undefined) {
    if (
      !Number.isInteger(args.httpPort) ||
      args.httpPort < 1024 ||
      args.httpPort > 65535
    ) {
      return {
        ok: false,
        error: `httpPort must be an integer in range 1024..65535 (got ${String(args.httpPort)})`,
      };
    }
  }

  // 4. Validate sidecar (if provided)
  if (args.sidecar !== undefined) {
    const s = args.sidecar;
    if (!s.image || typeof s.image !== 'string') {
      return { ok: false, error: 'sidecar.image must be a non-empty string' };
    }
    if (!Number.isInteger(s.port) || s.port < 1 || s.port > 65535) {
      return {
        ok: false,
        error: `sidecar.port must be an integer in range 1..65535 (got ${String(s.port)})`,
      };
    }
    if (
      !s.sessionMountPath ||
      typeof s.sessionMountPath !== 'string' ||
      !s.sessionMountPath.startsWith('/')
    ) {
      return {
        ok: false,
        error:
          'sidecar.sessionMountPath must be a non-empty absolute path (starts with /)',
      };
    }
    if (typeof s.sessionStorageGi !== 'number' || s.sessionStorageGi <= 0) {
      return {
        ok: false,
        error: `sidecar.sessionStorageGi must be a positive number (got ${String(s.sessionStorageGi)})`,
      };
    }
    if (s.egressPorts !== undefined) {
      for (const p of s.egressPorts) {
        if (!Number.isInteger(p) || p < 1 || p > 65535) {
          return {
            ok: false,
            error: `sidecar.egressPorts contains invalid port ${String(p)} (must be integer in 1..65535)`,
          };
        }
      }
    }
    if (s.env !== undefined) {
      for (const entry of s.env) {
        if (!entry.name || typeof entry.name !== 'string') {
          return {
            ok: false,
            error: `sidecar.env entry has empty or missing name`,
          };
        }
      }
    }
    if (s.apiUrlEnv !== undefined) {
      if (!s.apiUrlEnv || typeof s.apiUrlEnv !== 'string') {
        return {
          ok: false,
          error: 'sidecar.apiUrlEnv must be a non-empty string',
        };
      }
    }
    if (s.runAsUser !== undefined) {
      if (!Number.isInteger(s.runAsUser) || s.runAsUser <= 0) {
        return {
          ok: false,
          error: `sidecar.runAsUser must be a positive integer > 0 (got ${String(s.runAsUser)})`,
        };
      }
    }
  }

  // 5. Validate capabilities (if provided): keys must be a subset of the
  // known ChannelCapabilities flags, values must be boolean. Informational
  // only in v1 — no core code branches on it (see the addendum ruling).
  if (args.capabilities !== undefined) {
    for (const [key, value] of Object.entries(args.capabilities)) {
      if (!(CHANNEL_CAPABILITY_KEYS as readonly string[]).includes(key)) {
        return {
          ok: false,
          error: `capabilities has unknown key '${key}' (allowed: ${CHANNEL_CAPABILITY_KEYS.join(', ')})`,
        };
      }
      if (typeof value !== 'boolean') {
        return {
          ok: false,
          error: `capabilities.${key} must be a boolean (got ${typeof value})`,
        };
      }
    }
  }

  // Upsert
  const now = new Date().toISOString();
  db.run(
    `INSERT OR REPLACE INTO channel_manifest_overrides
      (channel_type, image, jid_prefix, registered_at, registered_by, http_port, sidecar, capabilities)
     VALUES (?, ?, ?, ?, ?, ?, ?, ?)`,
    [
      args.channel_type,
      args.image,
      jid_prefix,
      now,
      args.registered_by,
      args.httpPort ?? null,
      args.sidecar !== undefined ? JSON.stringify(args.sidecar) : null,
      args.capabilities !== undefined
        ? JSON.stringify(args.capabilities)
        : null,
    ],
  );
  saveDatabase();

  // Returned so the caller can await the ConfigMap write before reporting
  // success: a bootstrap started right after a register must stage the NEW
  // manifest, and the e2e ConfigMap read raced this (LIVE_TEST_PROGRESS cause 39).
  const reconciled = reconcile?.().catch((err) => {
    logger.warn({ err }, 'reconcile after channel manifest mutation failed');
  });

  return { ok: true, source: 'admin-registered', reconciled };
}

// ─── List ─────────────────────────────────────────────────────────────────────

/**
 * Return all admin-registered channel manifest overrides, ordered by channel_type.
 */
export function listChannelManifestOverrides(): OverrideRow[] {
  const rows = db.exec(
    `SELECT channel_type, image, jid_prefix, registered_at, registered_by, http_port, sidecar, capabilities
     FROM channel_manifest_overrides
     ORDER BY channel_type`,
  );
  if (rows.length === 0) return [];
  return rows[0].values.map((row) => {
    const sidecarJson = row[6] as string | null;
    const capabilitiesJson = row[7] as string | null;
    return {
      channel_type: row[0] as string,
      image: row[1] as string,
      jid_prefix: row[2] as string,
      registered_at: row[3] as string,
      registered_by: row[4] as string,
      http_port: (row[5] as number | null) ?? undefined,
      ...(sidecarJson !== null
        ? { sidecar: JSON.parse(sidecarJson) as SidecarSpec }
        : {}),
      ...(capabilitiesJson !== null
        ? { capabilities: JSON.parse(capabilitiesJson) as ChannelCapabilities }
        : {}),
    };
  });
}

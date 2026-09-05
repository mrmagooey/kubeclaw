// Parses the kubeclaw-credential-broker-config ConfigMap via
// kubeclaw.credential.v1, replacing this file's former source
// src/credential-broker/{config,resolver}.ts (moved to kubeclaw-infra —
// see docs/superpowers/specs/2026-09-02-repo-split-design.md §7). Core only
// CONSUMES this catalog (CatalogInformer, job-runner, channel-runner); it
// does not re-validate every zod constraint the broker used to enforce
// (id regex, non-empty destination/identity arrays, envVar casing,
// upstreamPort positivity, apiKeyShape.minLength positivity) and silently
// falls back to a default (443 for a falsy upstreamPort, 'header'/'bearer'
// for an unrecognised allowedPositions/headerScheme enum value) rather than
// rejecting it — the broker is the sole writer of this ConfigMap and still
// enforces those with its own zod schemas before publishing it.
import YAML from 'yaml';
import { fromJson, type JsonValue } from '@bufbuild/protobuf';
import {
  BrokerConfigSchema,
  HeaderScheme,
  CredentialPosition,
  type BrokerConfig as ProtoBrokerConfig,
} from './gen/kubeclaw/credential/v1/config_pb.js';

export interface CredentialField {
  name: string;
  envVar: string;
}
export interface ApiKeyShape {
  prefix: string;
  minLength: number;
}
export interface CatalogEntry {
  id: string;
  host: string;
  upstreamPort: number;
  credentialFields: CredentialField[];
  baseUrlEnvs: Record<string, string>;
  allowOperatorFallback: boolean;
  allowedPositions: Array<'header' | 'body'>;
  apiKeyShape?: ApiKeyShape;
}
export interface CredentialRef {
  kind: 'Secret';
  name: string;
  key: string;
}
export interface Mapping {
  id: string;
  destinations: string[];
  identities: string[];
  credentialRef: CredentialRef;
  headerScheme: 'bearer';
}
export interface BrokerConfig {
  mappings: Mapping[];
  catalog: CatalogEntry[];
}

// credential-broker-config.yaml (kubeclaw-infra repo) spells these enums in
// lowercase (headerScheme: bearer, allowedPositions: [header, body]);
// proto3 JSON requires the enum's name. This is the one mapping core owns
// so that ConfigMap format never needs to change.
const POSITION_TO_JSON_NAME: Record<'header' | 'body', string> = {
  header: 'CREDENTIAL_POSITION_HEADER',
  body: 'CREDENTIAL_POSITION_BODY',
};
const POSITION_FROM_ENUM: Partial<
  Record<CredentialPosition, 'header' | 'body'>
> = {
  [CredentialPosition.HEADER]: 'header',
  [CredentialPosition.BODY]: 'body',
};
const SCHEME_TO_JSON_NAME: Record<'bearer', string> = {
  bearer: 'HEADER_SCHEME_BEARER',
};
const SCHEME_FROM_ENUM: Partial<Record<HeaderScheme, 'bearer'>> = {
  [HeaderScheme.BEARER]: 'bearer',
};

function toProtoJson(parsed: unknown): JsonValue {
  const p = (parsed ?? {}) as { mappings?: unknown[]; catalog?: unknown[] };
  return {
    mappings: (p.mappings ?? []).map((m) => {
      const mm = m as Record<string, unknown>;
      return {
        ...mm,
        headerScheme:
          SCHEME_TO_JSON_NAME[mm.headerScheme as 'bearer'] ?? mm.headerScheme,
      };
    }),
    catalog: (p.catalog ?? []).map((c) => {
      const cc = c as Record<string, unknown>;
      const positions =
        (cc.allowedPositions as Array<'header' | 'body'> | undefined) ??
        (['header', 'body'] as const);
      return {
        ...cc,
        allowedPositions: positions.map(
          (pos) => POSITION_TO_JSON_NAME[pos] ?? pos,
        ),
      };
    }),
  };
}

export function loadBrokerConfig(yamlText: string): BrokerConfig {
  const parsed = YAML.parse(yamlText);
  const proto: ProtoBrokerConfig = fromJson(
    BrokerConfigSchema,
    toProtoJson(parsed),
    {
      ignoreUnknownFields: false,
    },
  );

  const catalog: CatalogEntry[] = proto.catalog.map((e) => {
    if (e.allowOperatorFallback && e.credentialFields.length !== 1) {
      throw new Error(
        `catalog entry ${e.id}: allowOperatorFallback requires exactly one credentialField`,
      );
    }
    const allowedPositions = e.allowedPositions.length
      ? e.allowedPositions.map((p) => POSITION_FROM_ENUM[p] ?? 'header')
      : (['header', 'body'] as const);
    return {
      id: e.id,
      host: e.host,
      upstreamPort: e.upstreamPort || 443, // proto3 default 0 -> zod-era default 443
      credentialFields: e.credentialFields.map((f) => ({
        name: f.name,
        envVar: f.envVar,
      })),
      baseUrlEnvs: e.baseUrlEnvs,
      allowOperatorFallback: e.allowOperatorFallback,
      allowedPositions: [...allowedPositions],
      apiKeyShape: e.apiKeyShape
        ? { prefix: e.apiKeyShape.prefix, minLength: e.apiKeyShape.minLength }
        : undefined,
    };
  });
  const ids = catalog.map((e) => e.id);
  if (new Set(ids).size !== ids.length) {
    throw new Error('catalog ids must be unique');
  }

  const mappings: Mapping[] = proto.mappings.map((m) => ({
    id: m.id,
    destinations: m.destinations,
    identities: m.identities,
    credentialRef: {
      kind: 'Secret',
      name: m.credentialRef?.name ?? '',
      key: m.credentialRef?.key ?? '',
    },
    headerScheme: SCHEME_FROM_ENUM[m.headerScheme] ?? 'bearer',
  }));

  return { mappings, catalog };
}

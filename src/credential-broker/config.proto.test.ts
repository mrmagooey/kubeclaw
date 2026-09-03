import { describe, it, expect } from 'vitest';
import { fromJson, toJson } from '@bufbuild/protobuf';
import { BrokerConfigSchema } from '../gen/kubeclaw/credential/v1/config_pb.js';
import { loadBrokerConfig } from './config.js';

const yamlText = `
mappings:
  - id: openai
    destinations: ["api.openai.com"]
    identities: ["spiffe://kubeclaw/ns/kubeclaw/sa/kubeclaw-channel"]
    credentialRef: { kind: Secret, name: kubeclaw-secrets, key: openai-api-key }
    headerScheme: bearer
catalog:
  - id: brave
    host: api.search.brave.com
    credentialFields:
      - { name: api_key, envVar: BRAVE_API_KEY }
`;

describe('kubeclaw.credential.v1 matches the zod schema', () => {
  it('parses the same document to the same catalog ids and hosts', () => {
    const viaZod = loadBrokerConfig(yamlText);
    const asJson = JSON.parse(JSON.stringify(viaZod));
    // zod emits headerScheme 'bearer'; proto enum JSON name is HEADER_SCHEME_BEARER
    asJson.mappings[0].headerScheme = 'HEADER_SCHEME_BEARER';
    asJson.catalog[0].allowedPositions = [
      'CREDENTIAL_POSITION_HEADER',
      'CREDENTIAL_POSITION_BODY',
    ];
    const viaProto = fromJson(BrokerConfigSchema, asJson, {
      ignoreUnknownFields: false,
    });
    expect(viaProto.catalog.map((c) => [c.id, c.host, c.upstreamPort])).toEqual(
      viaZod.catalog.map((c) => [c.id, c.host, c.upstreamPort]),
    );
    expect(viaProto.mappings[0].credentialRef?.name).toBe('kubeclaw-secrets');
    // round trip is stable
    expect(toJson(BrokerConfigSchema, viaProto)).toEqual(
      toJson(
        BrokerConfigSchema,
        fromJson(BrokerConfigSchema, toJson(BrokerConfigSchema, viaProto)),
      ),
    );
  });
});

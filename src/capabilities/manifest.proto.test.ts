import { describe, it, expect } from 'vitest';
import { fromJson } from '@bufbuild/protobuf';
import { CapabilitySpecSchema } from '../gen/kubeclaw/manifest/v1/manifest_pb.js';

describe('kubeclaw.manifest.v1.CapabilitySpec', () => {
  it('parses an mcp spec as written in values.yaml', () => {
    const spec = fromJson(
      CapabilitySpecSchema,
      {
        name: 'filesystem',
        kind: 'mcp',
        image: 'kubeclaw-agent:latest',
        port: 3000,
        path: '/mcp',
        channels: ['http'],
        allowedTools: ['read_file'],
      },
      { ignoreUnknownFields: false },
    );
    expect(spec.kind).toBe('mcp');
    expect(spec.allowedTools).toEqual(['read_file']);
  });
  it('parses a service spec', () => {
    const spec = fromJson(
      CapabilitySpecSchema,
      {
        name: 'rag',
        kind: 'service',
        image: 'ghcr.io/x/kubeclaw-capability-rag:1',
        rpcs: ['preprocess', 'post_turn'],
        effect: 'augment',
      },
      { ignoreUnknownFields: false },
    );
    expect(spec.rpcs).toEqual(['preprocess', 'post_turn']);
  });
  it('rejects unknown fields', () => {
    expect(() =>
      fromJson(
        CapabilitySpecSchema,
        { name: 'x', kind: 'mcp', image: 'i', backend: 'qdrant' },
        { ignoreUnknownFields: false },
      ),
    ).toThrow();
  });
  it('round-trips a service spec with order', () => {
    const spec = fromJson(
      CapabilitySpecSchema,
      {
        name: 'rag',
        kind: 'service',
        image: 'ghcr.io/x/kubeclaw-capability-rag:1',
        rpcs: ['preprocess'],
        effect: 'transform',
        order: 5,
      },
      { ignoreUnknownFields: false },
    );
    expect(spec.order).toBe(5);
  });
  it('parses a hook spec with shared path and order fields', () => {
    const spec = fromJson(
      CapabilitySpecSchema,
      {
        name: 'guard',
        kind: 'hook',
        image: 'i',
        hookPoints: ['tool.pre'],
        path: '/hook',
        order: 10,
      },
      { ignoreUnknownFields: false },
    );
    expect(spec.path).toBe('/hook');
  });
});

import { describe, it, expect } from 'vitest';
import { loadBrokerConfig } from './credential-config.js';

describe('loadBrokerConfig', () => {
  it('parses a mapping and preserves its headerScheme as a lowercase string', () => {
    const cfg = loadBrokerConfig(`
mappings:
  - id: anthropic
    destinations: ["api.anthropic.com"]
    identities: ["*"]
    credentialRef: { kind: Secret, name: kubeclaw-secrets, key: anthropic-api-key }
    headerScheme: bearer
catalog: []
`);
    expect(cfg.mappings).toHaveLength(1);
    expect(cfg.mappings[0].id).toBe('anthropic');
    expect(cfg.mappings[0].headerScheme).toBe('bearer');
    expect(cfg.catalog).toHaveLength(0);
  });

  it('defaults upstreamPort to 443 and allowedPositions to [header, body]', () => {
    const cfg = loadBrokerConfig(`
mappings: []
catalog:
  - id: replicate
    host: api.replicate.com
    credentialFields:
      - { name: token, envVar: REPLICATE_API_TOKEN }
    baseUrlEnvs: { REPLICATE_API_URL: "http://api.replicate.com" }
`);
    expect(cfg.catalog[0].upstreamPort).toBe(443);
    expect(cfg.catalog[0].allowOperatorFallback).toBe(false);
    expect(cfg.catalog[0].allowedPositions).toEqual(['header', 'body']);
    expect(cfg.catalog[0].baseUrlEnvs).toEqual({
      REPLICATE_API_URL: 'http://api.replicate.com',
    });
  });

  it('parses a multi-field catalog entry with an explicit upstreamPort', () => {
    const cfg = loadBrokerConfig(`
catalog:
  - id: jenkins
    host: jenkins.example.com
    upstreamPort: 8080
    credentialFields:
      - { name: user, envVar: JENKINS_USER }
      - { name: password, envVar: JENKINS_PASSWORD }
    allowedPositions: [header, body]
`);
    expect(cfg.catalog[0].credentialFields).toHaveLength(2);
    expect(cfg.catalog[0].upstreamPort).toBe(8080);
    expect(cfg.catalog[0].allowedPositions).toEqual(['header', 'body']);
  });

  it('rejects a multi-field entry with allowOperatorFallback=true', () => {
    expect(() =>
      loadBrokerConfig(`
catalog:
  - id: bad
    host: bad.example
    credentialFields:
      - { name: a, envVar: A }
      - { name: b, envVar: B }
    allowOperatorFallback: true
`),
    ).toThrow(/allowOperatorFallback/);
  });

  it('rejects duplicate catalog ids', () => {
    expect(() =>
      loadBrokerConfig(`
catalog:
  - id: dup
    host: a.example
    credentialFields: [{ name: t, envVar: T }]
  - id: dup
    host: b.example
    credentialFields: [{ name: t, envVar: T }]
`),
    ).toThrow(/unique/);
  });

  it('passes apiKeyShape through unchanged', () => {
    const cfg = loadBrokerConfig(`
catalog:
  - id: x
    host: x.example
    credentialFields: [{ name: t, envVar: T }]
    apiKeyShape: { prefix: "sk-", minLength: 20 }
`);
    expect(cfg.catalog[0].apiKeyShape).toEqual({
      prefix: 'sk-',
      minLength: 20,
    });
  });
});

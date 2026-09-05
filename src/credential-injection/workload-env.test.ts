import { describe, it, expect } from 'vitest';
import { execSync } from 'child_process';
import {
  workloadEnvForSidecar,
  ENV_HTTPS_PROXY,
  ENV_NO_PROXY,
} from './workload-env.js';

describe('workloadEnvForSidecar', () => {
  it('produces HTTPS_PROXY pointing at localhost', () => {
    const env = workloadEnvForSidecar({
      port: 8443,
      brokerAddress: 'kubeclaw-credential-broker',
    });
    const proxy = env.find((e) => e.name === ENV_HTTPS_PROXY);
    expect(proxy?.value).toBe('http://127.0.0.1:8443');
  });

  it('emits exactly 3 env entries and does not set any private-CA env vars', () => {
    // Envoy never terminates/MITMs the workload's TLS (no tls_certificate in
    // envoy-sidecar-config.yaml), and built-in/catalog destinations are
    // rewritten to http:// base URLs, so the workload never needs to trust a
    // private CA. Pointing SSL_CERT_FILE at one would REPLACE the system
    // trust store and break any direct HTTPS the workload does.
    const env = workloadEnvForSidecar({
      port: 8443,
      brokerAddress: 'kubeclaw-credential-broker',
    });
    expect(env).toHaveLength(3);
    expect(env.find((e) => e.name === 'NODE_EXTRA_CA_CERTS')).toBeUndefined();
    expect(env.find((e) => e.name === 'SSL_CERT_FILE')).toBeUndefined();
  });

  it('NO_PROXY includes kubeclaw-redis', () => {
    const env = workloadEnvForSidecar({
      port: 8443,
      brokerAddress: 'kubeclaw-credential-broker',
    });
    const noProxy = env.find((e) => e.name === ENV_NO_PROXY)?.value ?? '';
    expect(noProxy.split(',')).toContain('kubeclaw-redis');
  });

  it('NO_PROXY includes kubeclaw-credential-broker', () => {
    const env = workloadEnvForSidecar({
      port: 8443,
      brokerAddress: 'kubeclaw-credential-broker',
    });
    const noProxy = env.find((e) => e.name === ENV_NO_PROXY)?.value ?? '';
    expect(noProxy.split(',')).toContain('kubeclaw-credential-broker');
  });

  it('NO_PROXY includes ollama', () => {
    const env = workloadEnvForSidecar({
      port: 8443,
      brokerAddress: 'kubeclaw-credential-broker',
    });
    const noProxy = env.find((e) => e.name === ENV_NO_PROXY)?.value ?? '';
    expect(noProxy.split(',')).toContain('ollama');
  });

  it('NO_PROXY does NOT hardcode kubeclaw-qdrant (capabilities bypass via .svc)', () => {
    const env = workloadEnvForSidecar({
      port: 8443,
      brokerAddress: 'kubeclaw-credential-broker',
    });
    const noProxy = env.find((e) => e.name === ENV_NO_PROXY)?.value ?? '';
    expect(noProxy.split(',')).not.toContain('kubeclaw-qdrant');
    // In-cluster capability traffic still bypasses the broker via the .svc suffix.
    expect(noProxy.split(',')).toContain('.svc.cluster.local');
  });

  it('NO_PROXY includes .svc.cluster.local', () => {
    const env = workloadEnvForSidecar({
      port: 8443,
      brokerAddress: 'kubeclaw-credential-broker',
    });
    const noProxy = env.find((e) => e.name === ENV_NO_PROXY)?.value ?? '';
    expect(noProxy.split(',')).toContain('.svc.cluster.local');
  });
});

describe('helm chart NO_PROXY parity', () => {
  it('helm template renders the same NO_PROXY value as workloadEnvForSidecar', () => {
    // Enable an HTTP channel so channel-pods.yaml renders and includes credentialSidecarEnv.
    // Run from the repo root (vitest's cwd) — never a hardcoded checkout path,
    // which breaks outside the worktree it was authored in.
    const rendered = execSync(
      'helm template helm/kubeclaw --set channels.http.enabled=true',
      { cwd: process.cwd(), encoding: 'utf8' },
    );
    const expectedNoProxy =
      'localhost,127.0.0.1,kubeclaw-redis,kubeclaw-credential-broker,ollama,.svc,.svc.cluster.local,.cluster.local';
    expect(rendered).toContain(expectedNoProxy);

    // Verify the TS constant matches too
    const env = workloadEnvForSidecar({
      port: 8443,
      brokerAddress: 'kubeclaw-credential-broker',
    });
    const tsNoProxy = env.find((e) => e.name === ENV_NO_PROXY)?.value;
    expect(tsNoProxy).toBe(expectedNoProxy);
  });
});

// The operator-envVars-survive-credentialInjection-mode render tests live in
// e2e/helm-channel-pod-llm-broker-env.test.ts, which already has
// renderChart()/channelDocs() helpers and per-mode describes (sidecar, istio,
// off, sidecar auditOnly=true) to assert against the channel Deployment doc
// specifically rather than the whole render.

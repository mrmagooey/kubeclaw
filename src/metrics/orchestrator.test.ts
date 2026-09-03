import { describe, it, expect } from 'vitest';
import { Registry } from 'prom-client';
import { createOrchestratorMetrics } from './orchestrator.js';

describe('createOrchestratorMetrics', () => {
  it('registers expected metric names on the provided registry', async () => {
    const registry = new Registry();
    createOrchestratorMetrics(registry);
    const names = (await registry.getMetricsAsJSON()).map((m) => m.name);
    expect(names).toContain('kubeclaw_tool_job_spawned_total');
    expect(names).toContain('kubeclaw_tool_job_duration_seconds');
    expect(names).toContain('kubeclaw_tool_job_failures_total');
    expect(names).toContain('kubeclaw_redis_ipc_messages_total');
    expect(names).toContain('kubeclaw_group_queue_depth');
    expect(names).toContain('kubeclaw_specialist_resolutions_total');
    expect(names).toContain('kubeclaw_db_query_duration_seconds');
  });

  it('recordToolJobSpawn increments kubeclaw_tool_job_spawned_total with image label', async () => {
    const registry = new Registry();
    const m = createOrchestratorMetrics(registry);
    m.recordToolJobSpawn({ image: 'ghcr.io/kubeclaw/tool:latest' });
    const metrics = await registry.getMetricsAsJSON();
    const counter = metrics.find(
      (m) => m.name === 'kubeclaw_tool_job_spawned_total',
    );
    expect(counter?.values[0]?.value).toBe(1);
    expect(counter?.values[0]?.labels?.image).toBe(
      'ghcr.io/kubeclaw/tool:latest',
    );
  });

  it('recordToolJobDuration observes into the histogram', async () => {
    const registry = new Registry();
    const m = createOrchestratorMetrics(registry);
    m.recordToolJobDuration({ image: 'img', success: true, durationMs: 4200 });
    const metrics = await registry.getMetricsAsJSON();
    const hist = metrics.find(
      (m) => m.name === 'kubeclaw_tool_job_duration_seconds',
    );
    const sum = hist?.values.find(
      (v) => v.metricName === 'kubeclaw_tool_job_duration_seconds_sum',
    );
    expect(sum?.value).toBeCloseTo(4.2, 2);
  });

  it('recordRedisMessage increments with stream label', async () => {
    const registry = new Registry();
    const m = createOrchestratorMetrics(registry);
    m.recordRedisMessage({ stream: 'kubeclaw:spawn-tool-job' });
    m.recordRedisMessage({ stream: 'kubeclaw:spawn-tool-job' });
    const metrics = await registry.getMetricsAsJSON();
    const counter = metrics.find(
      (m) => m.name === 'kubeclaw_redis_ipc_messages_total',
    );
    expect(counter?.values[0]?.value).toBe(2);
  });

  it('recordIpcRejected increments kubeclaw_ipc_rejected_total with stream label', async () => {
    const registry = new Registry();
    const m = createOrchestratorMetrics(registry);
    m.recordIpcRejected({ stream: 'kubeclaw:task-requests' });
    const metrics = await registry.getMetricsAsJSON();
    const counter = metrics.find(
      (m) => m.name === 'kubeclaw_ipc_rejected_total',
    );
    expect(counter?.values[0]?.value).toBe(1);
    expect(counter?.values[0]?.labels?.stream).toBe('kubeclaw:task-requests');
  });

  describe('recordBootstrapManifestMismatch (Story 176)', () => {
    it('increments kubeclaw_bootstrap_manifest_mismatch_total with channel_type label', async () => {
      const registry = new Registry();
      const m = createOrchestratorMetrics(registry);
      m.recordBootstrapManifestMismatch({ channel_type: 'telegram' });
      const text = await registry.metrics();
      expect(text).toMatch(
        /kubeclaw_bootstrap_manifest_mismatch_total\{channel_type="telegram"\} 1/,
      );
    });

    it('counter appears in scrape output at 0 before any mismatch event', async () => {
      const registry = new Registry();
      createOrchestratorMetrics(registry);
      const text = await registry.metrics();
      expect(text).toMatch(/kubeclaw_bootstrap_manifest_mismatch_total/);
    });

    it('is registered in the metric names list', async () => {
      const registry = new Registry();
      createOrchestratorMetrics(registry);
      const names = (await registry.getMetricsAsJSON()).map((m) => m.name);
      expect(names).toContain('kubeclaw_bootstrap_manifest_mismatch_total');
    });
  });
});

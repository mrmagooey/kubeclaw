import { describe, it, expect } from 'vitest';
import {
  parseTaskRequest,
  parseFields,
  IpcValidationError,
} from './validate.js';
import { SpawnToolPodRequestSchema } from '../gen/kubeclaw/channel/v1/jobs_pb.js';

describe('parseTaskRequest', () => {
  it('accepts the exact field bag channel-runner sends for secret.add', () => {
    const r = parseTaskRequest({
      type: 'secret.add',
      resultStream: 'kubeclaw:secret-result:1-ab',
      groupFolder: 'main',
      group: 'main',
      catalogId: 'brave',
      fields: '{"api_key":"x"}',
    });
    expect(r.type).toBe('secret.add');
    expect(r.body.catalogId).toBe('brave');
  });
  it('accepts snake_case field names too', () => {
    const r = parseTaskRequest({ type: 'catalog.list', result_stream: 's' });
    expect(r.body.resultStream).toBe('s');
  });
  it('rejects an unknown type', () => {
    expect(() => parseTaskRequest({ type: 'drop_tables' })).toThrow(
      IpcValidationError,
    );
  });
  it('rejects the constructor prototype-pollution type cleanly', () => {
    expect(() => parseTaskRequest({ type: 'constructor' })).toThrow(
      /unknown type/,
    );
  });
  it('rejects an unknown field', () => {
    expect(() =>
      parseTaskRequest({ type: 'catalog.list', resultStream: 's', extra: '1' }),
    ).toThrow(/extra/);
  });
  it('accepts a task_run_report', () => {
    const r = parseTaskRequest({
      type: 'task_run_report',
      taskId: 't1',
      groupFolder: 'main',
      chatJid: 'http:alice',
      status: 'success',
      result: 'done',
      durationMs: '1200',
    });
    expect(r.type).toBe('task_run_report');
    expect(r.body.status).toBe('success');
  });
});

describe('parseFields', () => {
  it('parses spawn-tool-pod', () => {
    const m = parseFields(
      SpawnToolPodRequestSchema,
      'kubeclaw:spawn-tool-pod',
      {
        agentJobId: 'j',
        groupFolder: 'g',
        category: 'web_search',
        timeout: '30000',
        channel: 'http',
        requestId: 'r',
      },
    );
    expect(m.category).toBe('web_search');
  });
  it('names the stream in the error', () => {
    expect(() =>
      parseFields(SpawnToolPodRequestSchema, 'kubeclaw:spawn-tool-pod', {
        bogus: '1',
      }),
    ).toThrow(/kubeclaw:spawn-tool-pod/);
  });
});

import { describe, it, expect, vi } from 'vitest';

const getServiceEntries = vi.hoisted(() => vi.fn());
vi.mock('../../capabilities/client.js', () => ({ getServiceEntries }));
vi.mock('../../config.js', () => ({
  GROUPS_DIR: '/groups',
  KUBECLAW_CHANNEL: 'http',
}));
vi.mock('../../logger.js', () => ({
  logger: { info: vi.fn(), warn: vi.fn(), error: vi.fn(), debug: vi.fn() },
}));

import { buildDefaultPreprocessors } from './registry.js';

describe('buildDefaultPreprocessors', () => {
  it('builds a ServicePreprocessor per discovered service that implements preprocess, in order', () => {
    getServiceEntries.mockReturnValue([
      {
        name: 'transcribe',
        kind: 'service',
        endpoint: 'http://a:8080',
        kindMetadata: { rpcs: ['preprocess'], effect: 'transform', order: 0 },
      },
      {
        name: 'rag',
        kind: 'service',
        endpoint: 'http://b:8080',
        kindMetadata: { rpcs: ['preprocess'], effect: 'augment', order: 100 },
      },
      {
        name: 'analytics',
        kind: 'service',
        endpoint: 'http://c:8080',
        kindMetadata: { rpcs: ['post_turn'], effect: 'augment', order: 50 },
      },
    ]);
    const chain = buildDefaultPreprocessors('http');
    expect(getServiceEntries).toHaveBeenCalledWith('http');
    expect(chain.map((p) => p.name)).toEqual(['transcribe', 'rag']);
    expect(chain.map((p) => p.effect)).toEqual(['transform', 'augment']);
  });

  it('defaults to KUBECLAW_CHANNEL when no channel arg is given', () => {
    getServiceEntries.mockReturnValue([]);
    buildDefaultPreprocessors();
    expect(getServiceEntries).toHaveBeenCalledWith('http');
  });
});

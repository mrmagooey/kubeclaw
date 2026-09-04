import { describe, it, expect, vi, beforeAll, afterAll } from 'vitest';
import { mkdirSync, writeFileSync, rmSync } from 'node:fs';
import path from 'node:path';

const GROUPS_DIR = vi.hoisted(
  () => `/tmp/kubeclaw-service-preprocessor-test-${process.pid}`,
);
vi.mock('../../config.js', () => ({ GROUPS_DIR }));

import { ServicePreprocessor } from './service-preprocessor.js';

describe('ServicePreprocessor', () => {
  const augmentEntry = {
    name: 'rag',
    kind: 'service' as const,
    endpoint: 'http://kubeclaw-cap-rag:8080',
    kindMetadata: {
      rpcs: ['preprocess' as const],
      effect: 'augment' as const,
      order: 100,
    },
  };
  const transformEntry = {
    ...augmentEntry,
    name: 'transcribe',
    kindMetadata: {
      ...augmentEntry.kindMetadata,
      effect: 'transform' as const,
    },
  };

  it('returns the response prompt and persistedContent', async () => {
    const client = {
      preprocess: vi
        .fn()
        .mockResolvedValue({ prompt: 'ctx\nhi', persistedContent: undefined }),
    };
    const p = new ServicePreprocessor(
      augmentEntry,
      'http',
      () => client as never,
    );
    expect(p.effect).toBe('augment');
    await expect(p.apply({ groupFolder: 'g', prompt: 'hi' })).resolves.toEqual({
      prompt: 'ctx\nhi',
      persistedContent: undefined,
    });
    expect(client.preprocess).toHaveBeenCalledWith({
      groupFolder: 'g',
      prompt: 'hi',
      channel: 'http',
      attachments: [],
    });
  });

  it('is non-fatal: returns the input prompt when the call fails', async () => {
    const client = { preprocess: vi.fn().mockRejectedValue(new Error('down')) };
    const p = new ServicePreprocessor(
      augmentEntry,
      'http',
      () => client as never,
    );
    await expect(p.apply({ groupFolder: 'g', prompt: 'hi' })).resolves.toEqual({
      prompt: 'hi',
    });
  });

  describe('attachments (transform effect)', () => {
    const groupFolder = 'mygroup';
    const attachmentsDir = path.join(
      GROUPS_DIR,
      groupFolder,
      'attachments',
      'raw',
    );

    beforeAll(() => {
      mkdirSync(attachmentsDir, { recursive: true });
      writeFileSync(path.join(attachmentsDir, 'a.ogg'), Buffer.from([1, 2, 3]));
    });
    afterAll(() => {
      rmSync(GROUPS_DIR, { recursive: true, force: true });
    });

    it('sends attachment bytes for a voice marker to a transform service', async () => {
      const client = {
        preprocess: vi.fn().mockResolvedValue({
          prompt: '[Voice: hi]',
          persistedContent: undefined,
        }),
      };
      const p = new ServicePreprocessor(
        transformEntry,
        'http',
        () => client as never,
      );
      await p.apply({
        groupFolder,
        prompt: '[VoiceAttachment: attachments/raw/a.ogg]',
      });
      expect(client.preprocess).toHaveBeenCalledWith({
        groupFolder,
        prompt: '[VoiceAttachment: attachments/raw/a.ogg]',
        channel: 'http',
        attachments: [
          { path: 'attachments/raw/a.ogg', content: Buffer.from([1, 2, 3]) },
        ],
      });
    });

    it('skips a marker whose path escapes attachments/, without sending it', async () => {
      const client = {
        preprocess: vi
          .fn()
          .mockResolvedValue({ prompt: 'x', persistedContent: undefined }),
      };
      const p = new ServicePreprocessor(
        transformEntry,
        'http',
        () => client as never,
      );
      await p.apply({
        groupFolder,
        prompt: '[VoiceAttachment: attachments/raw/../../escape.ogg]',
      });
      expect(client.preprocess).toHaveBeenCalledWith({
        groupFolder,
        prompt: '[VoiceAttachment: attachments/raw/../../escape.ogg]',
        channel: 'http',
        attachments: [],
      });
    });

    it('an augment service still gets no attachments even with a marker present', async () => {
      const client = {
        preprocess: vi
          .fn()
          .mockResolvedValue({ prompt: 'x', persistedContent: undefined }),
      };
      const p = new ServicePreprocessor(
        augmentEntry,
        'http',
        () => client as never,
      );
      await p.apply({
        groupFolder,
        prompt: '[VoiceAttachment: attachments/raw/a.ogg]',
      });
      expect(client.preprocess).toHaveBeenCalledWith({
        groupFolder,
        prompt: '[VoiceAttachment: attachments/raw/a.ogg]',
        channel: 'http',
        attachments: [],
      });
    });
  });
});

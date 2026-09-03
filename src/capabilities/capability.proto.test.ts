import { describe, it, expect } from 'vitest';
import { fromJson, toJson } from '@bufbuild/protobuf';
import { PreprocessRequestSchema } from '../gen/kubeclaw/capability/v1/capability_pb.js';

describe('kubeclaw.capability.v1.PreprocessRequest attachments', () => {
  it('round-trips an attachment through base64 JSON', () => {
    const base64 = Buffer.from([1, 2, 3]).toString('base64');
    const req = fromJson(
      PreprocessRequestSchema,
      {
        groupFolder: 'grp',
        prompt: 'p',
        channel: 'irc',
        attachments: [{ path: 'attachments/raw/a.ogg', content: base64 }],
      },
      { ignoreUnknownFields: false },
    );
    expect(req.attachments).toHaveLength(1);
    expect(req.attachments[0].path).toBe('attachments/raw/a.ogg');
    expect(req.attachments[0].content).toEqual(new Uint8Array([1, 2, 3]));

    const json = toJson(PreprocessRequestSchema, req) as {
      attachments: { content: string }[];
    };
    expect(json.attachments[0].content).toBe(base64);
  });
});

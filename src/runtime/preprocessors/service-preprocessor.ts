/**
 * Preprocessor backed by a `service`-kind capability's CapabilityService.Preprocess RPC.
 *
 * `effect: 'augment'` services get the prompt only (no attachments) and their
 * persistedContent is discarded — they may only prefix the LLM-facing prompt.
 * `effect: 'transform'` services additionally get the raw bytes of any
 * attachment referenced by a marker in the prompt (e.g.
 * [VoiceAttachment: attachments/raw/a.ogg]), so an image/PDF/voice transform
 * service can read the file without its own filesystem access. A marker whose
 * resolved path escapes the group's attachments/ dir is skipped and warned,
 * never sent — same guard the deleted transcription-preprocessor used.
 */
import { readFile } from 'node:fs/promises';
import { resolve, sep } from 'node:path';
import { logger } from '../../logger.js';
import { GROUPS_DIR } from '../../config.js';
import { VOICE_ATTACHMENT_PATTERN } from '../../attachment-markers.js';
import type { CapabilityDiscoveryEntry } from '../../capabilities/types.js';
import {
  capabilityClientFor,
  type CapabilityClient,
} from './service-client.js';
import type {
  InboundPreprocessor,
  PreprocessorInput,
  PreprocessorResult,
} from './types.js';

type ServiceEntry = Extract<CapabilityDiscoveryEntry, { kind: 'service' }>;

async function collectAttachments(
  groupFolder: string,
  prompt: string,
): Promise<{ path: string; content: Uint8Array }[]> {
  const markers = [
    ...prompt.matchAll(new RegExp(VOICE_ATTACHMENT_PATTERN.source, 'g')),
  ];
  if (markers.length === 0) return [];

  const allowedBase = resolve(GROUPS_DIR, groupFolder, 'attachments');
  const attachments: { path: string; content: Uint8Array }[] = [];
  for (const m of markers) {
    const rawPath = m[1];
    const absPath = resolve(GROUPS_DIR, groupFolder, rawPath);
    if (absPath !== allowedBase && !absPath.startsWith(allowedBase + sep)) {
      logger.warn(
        { groupFolder, rawPath },
        'attachment marker path escapes attachments dir; skipping',
      );
      continue;
    }
    try {
      const content = await readFile(absPath);
      attachments.push({ path: rawPath, content });
    } catch (err) {
      logger.warn(
        { err, groupFolder, rawPath },
        'failed to read attachment; skipping',
      );
    }
  }
  return attachments;
}

export class ServicePreprocessor implements InboundPreprocessor {
  readonly name: string;
  readonly effect: 'transform' | 'augment';

  constructor(
    private readonly entry: ServiceEntry,
    private readonly channel: string,
    private readonly clientFor: (
      endpoint: string,
    ) => CapabilityClient = capabilityClientFor,
  ) {
    this.name = entry.name;
    this.effect = entry.kindMetadata.effect;
  }

  async apply({
    groupFolder,
    prompt,
  }: PreprocessorInput): Promise<PreprocessorResult> {
    try {
      const attachments =
        this.effect === 'transform'
          ? await collectAttachments(groupFolder, prompt)
          : [];
      const res = await this.clientFor(this.entry.endpoint).preprocess({
        groupFolder,
        prompt,
        channel: this.channel,
        attachments,
      });
      return this.effect === 'transform'
        ? {
            prompt: res.prompt,
            persistedContent: res.persistedContent ?? res.prompt,
          }
        : { prompt: res.prompt, persistedContent: undefined };
    } catch (err) {
      logger.warn(
        { err, capability: this.entry.name },
        'service preprocess failed; continuing',
      );
      return { prompt };
    }
  }
}

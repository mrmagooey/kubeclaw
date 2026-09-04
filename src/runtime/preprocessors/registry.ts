/**
 * Default inbound-preprocessor chain for a channel pod.
 *
 * One preprocessor per discovered `service` capability that implements
 * `preprocess`, in the chain's declared `order`. The chain (chain.ts) runs
 * all `transform` preprocessors before all `augment` preprocessors regardless
 * of registration order, so `order` only pins the within-effect sequence.
 */
import { KUBECLAW_CHANNEL } from '../../config.js';
import { getServiceEntries } from '../../capabilities/client.js';
import { ServicePreprocessor } from './service-preprocessor.js';
import type { InboundPreprocessor } from './types.js';

export function buildDefaultPreprocessors(
  channel: string = KUBECLAW_CHANNEL,
): InboundPreprocessor[] {
  return getServiceEntries(channel)
    .filter((e) => e.kindMetadata.rpcs.includes('preprocess'))
    .map((e) => new ServicePreprocessor(e, channel));
}

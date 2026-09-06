// Plain Connect client, not a docker fixture — needs @connectrpc/connect /
// @connectrpc/connect-node and the generated capability_pb, both already
// dependencies of core's root package.json. Run via tsx (see
// run-capability-conformance.sh) since it imports the generated .ts source
// directly rather than a compiled dist/ output.
import { createConnectTransport } from '@connectrpc/connect-node';
import { createClient } from '@connectrpc/connect';
import { CapabilityService } from '../src/gen/kubeclaw/capability/v1/capability_pb.js';

const baseUrl = process.argv[2];
const effect = process.argv[3]; // 'transform' | 'augment' | ''
const transport = createConnectTransport({ baseUrl, httpVersion: '1.1' });
const client = createClient(CapabilityService, transport);

const health = await client.health({});
if (health.status !== 1 /* SERVING */) {
  console.error('FAIL: Health returned', health.status);
  process.exit(1);
}
console.log('OK: Health SERVING');

const pre = await client.preprocess({
  groupFolder: 'conformance',
  prompt: 'please summarize the attached note',
  channel: 'conformance',
  attachments: [
    { path: 'attachments/raw/a.ogg', content: new Uint8Array([1, 2, 3]) },
  ],
});
if (typeof pre.prompt !== 'string' || pre.prompt.length === 0) {
  console.error('FAIL: Preprocess did not return a non-empty prompt');
  process.exit(1);
}
console.log('OK: Preprocess returned a non-empty prompt');
if (effect === 'augment' && pre.persistedContent !== undefined) {
  console.error(
    'FAIL: an augment-effect service must not set persistedContent (spec section 5)',
  );
  process.exit(1);
}
if (effect === 'augment')
  console.log('OK: persistedContent unset, as required for an augment effect');

await client.postTurn({
  groupFolder: 'conformance',
  userMessage: 'hi',
  agentResponse: 'hello',
  channel: 'conformance',
});
console.log('OK: PostTurn accepted');

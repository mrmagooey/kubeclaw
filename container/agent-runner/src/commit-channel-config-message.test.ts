import { describe, it, expect } from 'vitest';
import { buildCommitChannelConfigMessage } from './index.js';

// Regression test for the upgrade_channel defect: runUpgrade sets
// KUBECLAW_BOOTSTRAP_SKILL so the upgrade Job's agent enters bootstrap mode,
// but processCommitChannelConfig (src/k8s/ipc-redis-bootstrap.ts) only takes
// the upgrade branch when the published commit_channel_config message
// contains `upgradeFromPvc`. This must come from orchestrator plumbing
// (KUBECLAW_UPGRADE_FROM_PVC), never from the LLM's tool-call arguments.
describe('buildCommitChannelConfigMessage', () => {
  const args = {
    channel_type: 'http-echo',
    instance_name: 'my-echo',
    secret_data: { PORT: '8080' },
    runtime_pvc_lock_hash: 'deadbeef',
  };

  it('omits upgradeFromPvc for an initial bootstrap (undefined)', () => {
    const msg = buildCommitChannelConfigMessage(args, 'job-1', undefined);
    expect(msg).toEqual({
      type: 'commit_channel_config',
      bootstrapJobId: 'job-1',
      channel_type: 'http-echo',
      instance_name: 'my-echo',
      secret_data: { PORT: '8080' },
      runtime_pvc_lock_hash: 'deadbeef',
    });
    expect('upgradeFromPvc' in msg).toBe(false);
  });

  it('includes upgradeFromPvc verbatim for an upgrade Job', () => {
    const msg = buildCommitChannelConfigMessage(
      args,
      'job-2',
      'kubeclaw-channel-my-echo-runtime-v1',
    );
    expect(msg.upgradeFromPvc).toBe('kubeclaw-channel-my-echo-runtime-v1');
    expect(msg.bootstrapJobId).toBe('job-2');
  });

  it('never lets a malicious tool-call argument spoof upgradeFromPvc', () => {
    const spoofed = { ...args, upgradeFromPvc: 'attacker-controlled-pvc' };
    const msg = buildCommitChannelConfigMessage(spoofed, 'job-3', undefined);
    expect('upgradeFromPvc' in msg).toBe(false);
  });
});

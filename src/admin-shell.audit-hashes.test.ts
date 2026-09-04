import { describe, it, expect, vi } from 'vitest';

// lookupBootstrapAuditHashes reads the two registries (admin overrides first,
// Helm baseline second). Mock all four sources so the precedence is pinned.
vi.mock('./skills/orchestrator/bootstrap-skill-registry.js', () => ({
  listBootstrapSkillOverrides: vi
    .fn()
    .mockReturnValue([
      { name: 'bootstrap-x', content_hash: 'override-skill-hash' },
    ]),
  registerBootstrapSkill: vi.fn(),
  removeBootstrapSkill: vi.fn(),
  computeSkillHash: vi.fn(),
}));
vi.mock('./bootstrap-skills/reconciler.js', () => ({
  mergeSkills: vi.fn(),
  loadBaselineFromDisk: vi.fn().mockReturnValue([
    { name: 'bootstrap-x', content_hash: 'baseline-skill-hash' },
    { name: 'bootstrap-y', content_hash: 'baseline-y-hash' },
  ]),
  BootstrapSkillReconciler: class {
    apply() {
      return Promise.resolve();
    }
  },
}));
vi.mock('./skills/orchestrator/channel-manifest-registry.js', () => ({
  listChannelManifestOverrides: vi.fn().mockReturnValue([]),
  registerChannelManifest: vi.fn(),
}));
vi.mock('./channel-manifests/reconciler.js', () => ({
  mergeManifests: vi.fn(),
  renderChannelManifestConfigMapData: vi.fn(),
  loadBaselineFromDisk: vi
    .fn()
    .mockReturnValue([
      { channel_type: 'x', image: 'ghcr.io/kubeclaw/channel-x:1' },
    ]),
  ChannelManifestReconciler: class {
    apply() {
      return Promise.resolve();
    }
  },
}));
vi.mock('./db.js', () => ({ db: {}, initDatabase: vi.fn() }));

const { lookupBootstrapAuditHashes } = await import('./admin-shell.js');

describe('lookupBootstrapAuditHashes', () => {
  // Task 7 (repo-split): channel manifests moved from npm content (sha256
  // hash) to OCI image references, so manifestHashRequested is always ''.
  it('prefers the admin override skill hash; manifestHashRequested is always empty', () => {
    expect(lookupBootstrapAuditHashes('bootstrap-x', 'x')).toEqual({
      skillContentHash: 'override-skill-hash',
      manifestHashRequested: '',
    });
  });

  it('uses the baseline skill hash when there is no override', () => {
    expect(
      lookupBootstrapAuditHashes('bootstrap-y', 'x').skillContentHash,
    ).toBe('baseline-y-hash');
  });

  it('degrades to empty strings for unknown names rather than throwing', () => {
    expect(lookupBootstrapAuditHashes('nope', 'nope')).toEqual({
      skillContentHash: '',
      manifestHashRequested: '',
    });
  });
});

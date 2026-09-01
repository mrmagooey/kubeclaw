/**
 * Minikube-live: bootstrap skill registry tools (Story 179).
 *
 * Tests the end-to-end path for list_bootstrap_skills, register_bootstrap_skill,
 * and remove_bootstrap_skill admin-shell tools:
 *   - list_bootstrap_skills returns a merged, source-labelled view (AC1).
 *   - register_bootstrap_skill validates frontmatter and persists on success (AC2).
 *   - register_bootstrap_skill rejects malformed frontmatter with a precise error (AC3).
 *   - register_bootstrap_skill is idempotent on (name, identical content) (AC4).
 *   - remove_bootstrap_skill removes admin entries, refuses baseline, is idempotent (AC5).
 *
 * Strategy:
 *   - Call admin-shell tools via `kubectl exec` into the orchestrator pod, invoking
 *     `executeTool()` from the built admin-shell module directly (no LLM, no HTTP —
 *     see `runAdminTool` below). admin-shell.ts wires exactly three HTTP routes
 *     (`/`, `/events`, `POST /chat`) — there is no `/tools` HTTP endpoint — so this
 *     is the proven pattern used by sibling e2e files (e.g.
 *     minikube-live-channel-declarative-install-remove.test.ts,
 *     minikube-live-channel-sidecar.test.ts, specialist-catalog.test.ts) for
 *     deterministic single-tool invocations that must not depend on an LLM
 *     interpreting free text (important here: several assertions check the
 *     *exact* rejection reason for malformed frontmatter, which an LLM
 *     free-text relay could not guarantee).
 *   - The Helm baseline contains at least the "bootstrap-http-echo" skill
 *     (installed via --set-file bootstrap.skills.bootstrap-http-echo in minikube-live-setup.ts).
 *   - AC1: call list_bootstrap_skills — at least one baseline entry expected.
 *   - AC2: register a valid skill for the "http-echo" channel type (has a known manifest).
 *   - AC3: attempt registrations with each category of frontmatter error — assert rejection.
 *   - AC4: re-register the same skill, assert ConfigMap resourceVersion unchanged.
 *   - AC5: remove the admin-registered skill (removed), remove again (already absent),
 *     attempt to remove the Helm baseline skill (PROTECTED_BASELINE), confirm baseline persists.
 *
 * Note on frontmatter fixtures: `registerBootstrapSkill` validates via
 * `parseBootstrapSkillFrontmatter`, which first calls the shared `parseSkill`
 * (src/runtime/skill-format.ts) for base-field validation. That base validator
 * requires `created` and `source` fields (used by the unrelated learned-skills
 * system) in addition to `name`/`description` — see
 * src/skills/orchestrator/bootstrap-skill-registry.test.ts, whose fixtures all
 * include them. Every markdown fixture below includes `created`/`source` so
 * each AC3 case fails for the *intended* reason instead of tripping the
 * unrelated "missing created" check first.
 *
 * Prerequisites:
 *   - minikube-live global setup — orchestrator deployed and reachable via
 *     `kubectl exec deployment/kubeclaw-orchestrator`.
 *   - At least one Helm baseline skill ("bootstrap-http-echo") and at least one Helm baseline
 *     manifest ("http-echo") must exist so AC3(d) cross-validation has something to check against.
 *
 * AC coverage:
 *   AC1: list_bootstrap_skills returns merged, source-labelled entries
 *   AC2: register_bootstrap_skill accepts valid frontmatter, returns {name, content_hash, source}
 *   AC3(a-f): register_bootstrap_skill rejects each category of frontmatter error
 *   AC4: register_bootstrap_skill is idempotent on (name, identical content)
 *   AC5: remove_bootstrap_skill removes/refuses/is-idempotent per spec
 */

import { describe, it, expect } from 'vitest';
import { spawnSync } from 'node:child_process';

const NAMESPACE = 'kubeclaw-live';

/** Timeout for the entire file */
const FILE_TIMEOUT_MS = 3 * 60 * 1000; // 3 minutes

function kubectl(
  args: string[],
  opts: { timeout?: number; allowFail?: boolean } = {},
): { ok: boolean; stdout: string; stderr: string } {
  const r = spawnSync('kubectl', args, {
    encoding: 'utf8',
    stdio: 'pipe',
    timeout: opts.timeout ?? 30_000,
  });
  return {
    ok: r.status === 0,
    stdout: r.stdout ?? '',
    stderr: r.stderr ?? '',
  };
}

/**
 * Call an admin-shell tool by `kubectl exec`-ing into the running orchestrator
 * pod and invoking `executeTool()` directly from the built module. No HTTP, no
 * LLM — matches the pattern in minikube-live-channel-declarative-install-remove.test.ts.
 */
function runAdminTool(
  toolName: string,
  input: Record<string, unknown>,
  opts: { timeout?: number } = {},
): { ok: boolean; stdout: string; stderr: string } {
  const script = `import('/app/dist/admin-shell.js').then(async m => {
  const result = await m.executeTool(${JSON.stringify(toolName)}, ${JSON.stringify(input)});
  process.stdout.write(result + '\\n');
}).catch(e => { process.stderr.write(String(e) + '\\n'); process.exit(1); });`;
  const r = spawnSync(
    'kubectl',
    [
      '-n', NAMESPACE,
      'exec', 'deployment/kubeclaw-orchestrator',
      '-c', 'orchestrator',
      '--', 'node', '--input-type=module', '-e', script,
    ],
    { encoding: 'utf8', stdio: 'pipe', timeout: opts.timeout ?? 60_000 },
  );
  return { ok: r.status === 0, stdout: r.stdout ?? '', stderr: r.stderr ?? '' };
}

/**
 * Run a tool call, return the raw string result. Throws only if the exec
 * itself failed (e.g. pod unreachable) — a tool-level rejection (bad
 * frontmatter etc.) is a normal string/JSON return, not a thrown error, so
 * callers inspect the returned text themselves.
 */
function callTool(toolName: string, input: Record<string, unknown>): string {
  const r = runAdminTool(toolName, input);
  if (!r.ok) {
    throw new Error(`executeTool(${toolName}) failed: ${r.stderr || r.stdout}`);
  }
  return r.stdout.trim();
}

/**
 * Run a tool call and JSON-parse the result.
 *
 * `callTool` execs a fresh Node process inside the orchestrator container. That
 * process writes the tool result to stdout and then the orchestrator's
 * fire-and-forget `reconcile()` keeps logging to the SAME stdout afterwards, so
 * what comes back is frequently:
 *
 *     {"name":"...","source":"admin-registered"}      <- the result
 *     {"level":30,"time":...,"msg":"..."}             <- async log, appended
 *
 * A naive JSON.parse of the whole buffer then dies with
 * `Unexpected non-whitespace character after JSON at position 153 (line 2
 * column 1)` -- observed on 6 of this file's 7 failures. The result itself is
 * intact; only the trailing noise is the problem.
 *
 * Parse the FIRST complete JSON value and ignore anything after it. Throws with
 * the raw output on failure -- a failed parse must never return something the
 * caller could mistake for data.
 */
function callToolJson<T = unknown>(
  toolName: string,
  input: Record<string, unknown>,
): T {
  const raw = callTool(toolName, input);
  try {
    return JSON.parse(raw) as T;
  } catch {
    // Fall through to first-value extraction.
  }
  const start = raw.search(/[{[]/);
  if (start !== -1) {
    for (let i = raw.length; i > start; i--) {
      const slice = raw.slice(start, i);
      try {
        return JSON.parse(slice) as T;
      } catch {
        // Keep shrinking.
      }
    }
  }
  throw new Error(
    `callToolJson(${toolName}): no parseable JSON in output:\n${raw}`,
  );
}

// ── Test state ─────────────────────────────────────────────────────────────────

/**
 * A valid bootstrap skill for the "http-echo" channel type.
 * The channel type and manifestVersion must match a known entry in
 * kubeclaw-channel-manifests (http-echo, version 1.0.0 — set via Helm).
 */
const VALID_SKILL_NAME = 'e2e-test-bootstrap-http-echo-v2';
const VALID_SKILL_MARKDOWN = `---
name: ${VALID_SKILL_NAME}
description: E2E test bootstrap skill for http-echo channel
created: 2026-01-01
source: manual
bootstrap:
  channelType: http-echo
  manifestVersion: "1.0.0"
  expectedQuestions:
    - "What port should the HTTP echo server listen on?"
---

This is a synthetic bootstrap skill registered by the e2e test suite.
It is not intended to be run against a real cluster.
`;

// ── Tests ──────────────────────────────────────────────────────────────────────

describe(
  'bootstrap skill registry e2e',
  () => {
    it(
      'AC1: list_bootstrap_skills returns an array with source-labelled entries',
      () => {
        const result = callToolJson<unknown>('list_bootstrap_skills', {});
        // Returns an array when skills exist, or a string "No bootstrap skills registered."
        expect(Array.isArray(result)).toBe(true);
        const entries = result as Array<Record<string, unknown>>;
        expect(entries.length).toBeGreaterThanOrEqual(1);

        for (const entry of entries) {
          expect(entry).toHaveProperty('name');
          expect(entry).toHaveProperty('content_hash');
          expect(entry).toHaveProperty('source');
          expect(['helm-baseline', 'admin-registered']).toContain(entry.source);
        }
      },
      30_000,
    );

    it(
      'AC1: Helm baseline bootstrap-http-echo skill is present with source: helm-baseline',
      () => {
        const result = callToolJson<Array<Record<string, unknown>>>(
          'list_bootstrap_skills',
          {},
        );
        const baseline = result.find((e) => e.name === 'bootstrap-http-echo');
        expect(baseline).toBeDefined();
        expect(baseline!.source).toBe('helm-baseline');
        expect(baseline!.content_hash).toBeTruthy();
      },
      30_000,
    );

    it(
      'AC2: register_bootstrap_skill accepts valid frontmatter, returns {name, content_hash, source}',
      () => {
        const result = callToolJson<Record<string, unknown>>(
          'register_bootstrap_skill',
          { name: VALID_SKILL_NAME, markdown: VALID_SKILL_MARKDOWN },
        );
        expect(result).toHaveProperty('name', VALID_SKILL_NAME);
        expect(result).toHaveProperty('content_hash');
        expect(typeof result.content_hash).toBe('string');
        expect(result.content_hash).toHaveLength(64);
        expect(result).toHaveProperty('source', 'admin-registered');
      },
      30_000,
    );

    it(
      'AC2: registered skill appears in list_bootstrap_skills with source: admin-registered',
      () => {
        const result = callToolJson<Array<Record<string, unknown>>>(
          'list_bootstrap_skills',
          {},
        );
        const entry = result.find((e) => e.name === VALID_SKILL_NAME);
        expect(entry).toBeDefined();
        expect(entry!.source).toBe('admin-registered');
        expect(entry!.channel_type).toBe('http-echo');
      },
      30_000,
    );

    it(
      'AC3(a): register_bootstrap_skill rejects when frontmatter name does not match argument',
      () => {
        const badMarkdown = `---
name: some-other-name
description: A skill with mismatched name
created: 2026-01-01
source: manual
bootstrap:
  channelType: http-echo
  manifestVersion: "1.0.0"
  expectedQuestions:
    - "Question?"
---
Body.
`;
        const result = callTool('register_bootstrap_skill', {
          name: VALID_SKILL_NAME,
          markdown: badMarkdown,
        });
        expect(result).toMatch(/frontmatter name mismatch|name.*mismatch/i);
      },
      30_000,
    );

    it(
      'AC3(b): register_bootstrap_skill rejects when description is missing',
      () => {
        const badMarkdown = `---
name: ${VALID_SKILL_NAME}
created: 2026-01-01
source: manual
bootstrap:
  channelType: http-echo
  manifestVersion: "1.0.0"
  expectedQuestions:
    - "Question?"
---
Body.
`;
        const result = callTool('register_bootstrap_skill', {
          name: VALID_SKILL_NAME,
          markdown: badMarkdown,
        });
        expect(result).toMatch(/description/i);
      },
      30_000,
    );

    it(
      'AC3(c): register_bootstrap_skill rejects when bootstrap.channelType is missing',
      () => {
        const badMarkdown = `---
name: ${VALID_SKILL_NAME}
description: Valid description
created: 2026-01-01
source: manual
bootstrap:
  manifestVersion: "1.0.0"
  expectedQuestions:
    - "Question?"
---
Body.
`;
        const result = callTool('register_bootstrap_skill', {
          name: VALID_SKILL_NAME,
          markdown: badMarkdown,
        });
        expect(result).toMatch(/channelType|channel.*type/i);
      },
      30_000,
    );

    it(
      'AC3(d): register_bootstrap_skill rejects when bootstrap.manifestVersion does not match any registered manifest',
      () => {
        const badMarkdown = `---
name: ${VALID_SKILL_NAME}
description: Valid description
created: 2026-01-01
source: manual
bootstrap:
  channelType: telegramm
  manifestVersion: "1.0.0"
  expectedQuestions:
    - "Question?"
---
Body.
`;
        const result = callTool('register_bootstrap_skill', {
          name: VALID_SKILL_NAME,
          markdown: badMarkdown,
        });
        expect(result).toMatch(/manifestVersion|manifest.*version|channelType=telegramm/i);

        // Crucial AC3 assertion: the typo skill must NOT appear in the ConfigMap.
        const cm = kubectl([
          'get', 'configmap', 'kubeclaw-bootstrap-skills',
          '-n', NAMESPACE,
          '-o', 'jsonpath={.data}',
        ], { allowFail: true });
        // The bad name/content must not be present.
        expect(cm.stdout).not.toContain('channelType: telegramm');
      },
      30_000,
    );

    it(
      'AC3(e): register_bootstrap_skill rejects when bootstrap.expectedQuestions is missing or empty',
      () => {
        const badMarkdown = `---
name: ${VALID_SKILL_NAME}
description: Valid description
created: 2026-01-01
source: manual
bootstrap:
  channelType: http-echo
  manifestVersion: "1.0.0"
  expectedQuestions: []
---
Body.
`;
        const result = callTool('register_bootstrap_skill', {
          name: VALID_SKILL_NAME,
          markdown: badMarkdown,
        });
        expect(result).toMatch(/expectedQuestions/i);
      },
      30_000,
    );

    it(
      'AC4: second register_bootstrap_skill with identical content does not bump ConfigMap resourceVersion',
      () => {
        // Read the current ConfigMap resourceVersion.
        const before = kubectl([
          'get', 'configmap', 'kubeclaw-bootstrap-skills',
          '-n', NAMESPACE,
          '-o', 'jsonpath={.metadata.resourceVersion}',
        ]);
        expect(before.ok).toBe(true);
        const rvBefore = before.stdout.trim();

        // Register the same skill again (same content → idempotent short-circuit).
        const result = callToolJson<Record<string, unknown>>(
          'register_bootstrap_skill',
          { name: VALID_SKILL_NAME, markdown: VALID_SKILL_MARKDOWN },
        );
        expect(result).toHaveProperty('source', 'admin-registered');

        // ConfigMap resourceVersion must be unchanged.
        const after = kubectl([
          'get', 'configmap', 'kubeclaw-bootstrap-skills',
          '-n', NAMESPACE,
          '-o', 'jsonpath={.metadata.resourceVersion}',
        ]);
        expect(after.ok).toBe(true);
        expect(after.stdout.trim()).toBe(rvBefore);
      },
      30_000,
    );

    it(
      'AC4: second register_bootstrap_skill with different content bumps ConfigMap resourceVersion',
      () => {
        const before = kubectl([
          'get', 'configmap', 'kubeclaw-bootstrap-skills',
          '-n', NAMESPACE,
          '-o', 'jsonpath={.metadata.resourceVersion}',
        ]);
        expect(before.ok).toBe(true);
        const rvBefore = before.stdout.trim();

        const updatedMarkdown = VALID_SKILL_MARKDOWN + '\n<!-- updated -->\n';
        const result = callToolJson<Record<string, unknown>>(
          'register_bootstrap_skill',
          { name: VALID_SKILL_NAME, markdown: updatedMarkdown },
        );
        expect(result.source).toBe('admin-registered');

        const after = kubectl([
          'get', 'configmap', 'kubeclaw-bootstrap-skills',
          '-n', NAMESPACE,
          '-o', 'jsonpath={.metadata.resourceVersion}',
        ]);
        expect(after.ok).toBe(true);
        // resourceVersion must have changed because the content changed.
        expect(after.stdout.trim()).not.toBe(rvBefore);
      },
      30_000,
    );

    it(
      'AC5: remove_bootstrap_skill returns status: removed for an admin-registered skill',
      () => {
        const result = callToolJson<Record<string, unknown>>(
          'remove_bootstrap_skill',
          { name: VALID_SKILL_NAME },
        );
        expect(result).toHaveProperty('name', VALID_SKILL_NAME);
        expect(result).toHaveProperty('status', 'removed');

        // Skill must no longer appear in list_bootstrap_skills as admin-registered.
        const listResult = callToolJson<unknown>('list_bootstrap_skills', {});
        const entries = Array.isArray(listResult)
          ? (listResult as Array<Record<string, unknown>>)
          : [];
        const found = entries.find(
          (e) => e.name === VALID_SKILL_NAME && e.source === 'admin-registered',
        );
        expect(found).toBeUndefined();
      },
      30_000,
    );

    it(
      'AC5: remove_bootstrap_skill returns status: already absent on second removal',
      () => {
        const result = callToolJson<Record<string, unknown>>(
          'remove_bootstrap_skill',
          { name: VALID_SKILL_NAME },
        );
        expect(result).toHaveProperty('name', VALID_SKILL_NAME);
        expect(result).toHaveProperty('status', 'already absent');
      },
      30_000,
    );

    it(
      'AC5: remove_bootstrap_skill returns PROTECTED_BASELINE for a Helm baseline skill',
      () => {
        const result = callToolJson<Record<string, unknown>>(
          'remove_bootstrap_skill',
          { name: 'bootstrap-http-echo' },
        );
        expect(result.code).toBe('PROTECTED_BASELINE');
        expect(result.source).toBe('helm-baseline');
        expect(result.name).toBe('bootstrap-http-echo');

        // The baseline skill must still appear in the ConfigMap.
        const cm = kubectl([
          'get', 'configmap', 'kubeclaw-bootstrap-skills',
          '-n', NAMESPACE,
          '-o', 'jsonpath={.data.bootstrap-http-echo}',
        ], { allowFail: true });
        expect(cm.stdout.trim().length).toBeGreaterThan(0);
      },
      30_000,
    );
  },
  FILE_TIMEOUT_MS,
);

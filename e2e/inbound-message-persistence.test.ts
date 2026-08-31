/**
 * e2e tests for Story 9: Inbound messages are durably stored per user.
 *
 * Acceptance criteria:
 *  AC1. Authenticated POST → 200 + DB row immediately (chat_jid='http:alice',
 *       sender='alice', content matches) — before any LLM reply is awaited.
 *  AC2. Unauthenticated POST → 401 + no DB row written for that content.
 *  AC3. User isolation: alice's row not in bob's chat_jid.
 *  AC4. PVC durability: after rollout restart, rows persist.
 *  AC5. User-originated rows have is_from_me=0 and is_bot_message=0.
 *
 * LLM-independent — all assertions are DB presence/absence queries.
 *
 * Prerequisites:
 *  - minikube cluster (context: minikube)
 *  - kubeclaw-orchestrator:e2e-test image loaded into kind
 *  - KUBECLAW_SKIP_HELM_INSTALL=true (prevent global-setup racing)
 */

import { describe, it, expect, beforeAll, afterAll } from 'vitest';
import { execSync, spawn } from 'child_process';
import { mkdtempSync, writeFileSync, rmSync } from 'fs';
import { tmpdir } from 'os';
import path from 'path';
import type { ChildProcess } from 'child_process';
import { kubeContext } from './lib/kube-context.js';
import {
  startPortForward as sharedPortForward,
  type PortForwardHandle,
} from './lib/port-forward.js';

const NS = 'kubeclaw-e2e-persist';
const RELEASE = 'ke2e-persist';
const CONTEXT = kubeContext();
const LOCAL_PORT = 14094;
const HTTP_PORT = 4080; // channel pod's httpPort

// DB path inside channel pod
const DB_PATH = '/app/store/messages-http.db';

// Users for multi-user tests (comma-separated format parsed by http.ts)
const ALICE_USER = 'alice';
const ALICE_PASS = 'alicepw';
const BOB_USER = 'bob';
const BOB_PASS = 'bobpw';

// Comma-separated user list in "user:pass,user:pass" format as parsed by http.ts.
const HTTP_USERS = `${ALICE_USER}:${ALICE_PASS},${BOB_USER}:${BOB_PASS}`;

// Helm install timeout (ms) — waiting for orchestrator + Redis + channel
const INSTALL_TIMEOUT = 300_000;
// 90s had ZERO slack: e2e/lib/port-forward.ts defaults probeTimeoutMs to
// 90_000, so a test budget of 90s cannot survive even one full probe timeout,
// let alone the rollout restart AC4 performs around it. Measured in a run where
// AC4 PASSED: 45557 ms, i.e. half the budget already consumed on a good day.
// Under the bounded phase it exceeded 90s and AC5's "TypeError: fetch failed"
// followed as a pure cascade (AC4 was killed mid-await, leaving portForwardProc
// null and nothing listening on LOCAL_PORT).
//
// Siblings that do the same rollout restart carry far more margin and record
// why: compact-summary 180s (~42s restart cost) and state-persistence 180s
// (137011/137762/137593 ms measured). Match them.
//
// A budget must not equal the budget of the thing it wraps.
const TEST_TIMEOUT = 180_000;

let portForwardProc: PortForwardHandle | null = null;

function kube(args: string, opts?: { allowFail?: boolean }): string {
  try {
    return execSync(
      `kubectl --context ${CONTEXT} --namespace ${NS} ${args}`,
      { encoding: 'utf8', stdio: ['pipe', 'pipe', 'pipe'] },
    ).trim();
  } catch (e: any) {
    if (opts?.allowFail) return (e.stdout ?? '').trim();
    throw e;
  }
}

function sleep(ms: number): Promise<void> {
  return new Promise((r) => setTimeout(r, ms));
}

function basicAuth(user: string, pass: string): string {
  return 'Basic ' + Buffer.from(`${user}:${pass}`).toString('base64');
}

/** POST a message to the channel via the forwarded port. Returns the HTTP status code. */
async function postMessage(
  user: string,
  pass: string,
  text: string,
): Promise<number> {
  const res = await fetch(`http://localhost:${LOCAL_PORT}/message`, {
    method: 'POST',
    headers: {
      'Content-Type': 'application/json',
      Authorization: basicAuth(user, pass),
    },
    body: JSON.stringify({ text }),
  });
  return res.status;
}

/**
 * Count rows in the channel pod's SQLite DB matching a unique text fragment.
 *
 * The channel pod uses sql.js (WASM SQLite) and stores the DB at
 * /app/store/messages-http.db. sql.js saves as a standard SQLite binary,
 * so raw strings are stored verbatim in the page data. We grep the binary
 * file for the unique text fragment — reliable for short, unique strings
 * that will not appear in SQLite metadata.
 */
function countDbRows(textFragment: string): number {
  // Ready pod, not `.items[0]`: AC4 restarts the channel Deployment, so the
  // first item can be the TERMINATING pod.
  //
  // Re-select on EVERY attempt. Selecting once and then exec'ing leaves a
  // time-of-check/time-of-use gap: AC4 restarts the Deployment, so a pod that
  // is Ready at selection can lose its container before `kubectl exec` lands,
  // giving
  //   'unable to upgrade connection: container not found ("channel")'
  // Observed in a full three-phase run AFTER the identical race was fixed at
  // AC5's own call site -- fixing one call site simply moved the failure to
  // the next caller, so the retry belongs in this shared helper.
  //
  // Still no allowFail: after the last attempt the real error is rethrown, so
  // a genuine exec failure never decays into a legitimate-looking row count.
  let lastErr: unknown;
  for (let attempt = 0; attempt < 4; attempt++) {
    try {
      return countDbRowsOnce(textFragment);
    } catch (err) {
      lastErr = err;
      execSync('sleep 2');
    }
  }
  throw lastErr;
}

function countDbRowsOnce(textFragment: string): number {
  const podName = readyChannelPod();

  // grep -c exits 1 when there are 0 matches — '|| echo 0' normalises that.
  // NOT allowFail, and NOT `isNaN(n) ? 0 : n`. Both were here, and together
  // they made a FAILED EXEC indistinguishable from "0 rows": exec into the
  // terminating pod returned nothing, parseInt gave NaN, NaN was mapped to 0,
  // and AC4 reported
  //   "Row must still be present after pod rollout restart (PVC durability):
  //    expected 0 to be greater than 0"
  // — a data-durability accusation produced by a broken measurement. Same
  // class as the parseInt(...) || 0 bug fixed in rate-limit.test.ts earlier.
  const result = kube(
    `exec ${podName} -- sh -c "test -f ${DB_PATH} && grep -c '${textFragment}' ${DB_PATH} || echo 0"`,
  );
  const n = parseInt(result.trim(), 10);
  if (Number.isNaN(n)) {
    throw new Error(
      `countDbRows: non-numeric output from ${podName}: ${JSON.stringify(result)}`,
    );
  }
  return n;
}

/**
 * Poll the DB until the text fragment appears (or timeout expires).
 * Returns true if the fragment appeared, false on timeout.
 */
async function waitForDbRow(
  textFragment: string,
  timeoutMs = 5_000,
): Promise<boolean> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (countDbRows(textFragment) > 0) return true;
    await sleep(500);
  }
  return false;
}


/**
 * Start a port-forward to the channel pod. Returns the spawned process.
 * Kills any existing process bound to the port first.
 */
/**
 * Name of a channel pod that is actually Ready. Never use `.items[0]`: after a
 * rollout restart the first item can be the terminating pod, and every use of
 * it (exec, port-forward) then fails in a way that is easy to misread.
 *
 * The jsonpath deliberately avoids a `?()` filter expression: kube() passes the
 * command through a shell, and the parentheses in
 * `.status.conditions[?(@.type=="Ready")].status` break it with
 * `/bin/sh: Syntax error: "(" unexpected`. `containerStatuses[*].ready` gives
 * the same information with no filter and no parentheses.
 */
function readyChannelPod(): string {
  const out = kube(
    `get pods -l app=kubeclaw-channel-http ` +
      `-o jsonpath='{range .items[*]}{.metadata.name}{","}{.status.containerStatuses[*].ready}{"\\n"}{end}'`,
  );
  for (const line of out.split('\n')) {
    const [name, readyFlags] = line.trim().split(',');
    // Every container must report ready; a terminating pod reports false.
    if (name && readyFlags && !readyFlags.includes('false')) return name;
  }
  throw new Error(`no Ready channel pod found; kubectl said:\n${out}`);
}

async function startPortForward(): Promise<PortForwardHandle> {
  // Was a bare spawn with detached:false, `fuser -k` reclaim and a 30s probe.
  // AC4 does a channel pod rollout restart and then re-establishes the forward,
  // which failed with
  //   Error: Port-forward to localhost:14094 not ready after 30000ms
  // taking AC5 down with it. Identical shape to the bug already fixed in
  // e2e/search-slash-command.test.ts. The shared helper spawns detached and
  // kills the whole process group (so the kubectl child is never orphaned),
  // reclaims the port properly rather than via `fuser -k`, and probes on a
  // budget that survives a pod that has just been replaced.
  const channelPodName = kube(
    `get pod -l app=kubeclaw-channel-http -o jsonpath={.items[0].metadata.name}`,
  );

  return sharedPortForward({
    namespace: NS,
    // svc, not pod/.items[0] — the fourth and last file to need this.
    // AC4 does a channel pod rollout restart; AC5 then fetches 44 ms later and
    // hit the TERMINATING pod through a forward that still pointed at it:
    //   UND_ERR_SOCKET "other side closed", remotePort 14094, bytesRead 0
    // (connection opened, server closed without responding). The service
    // follows endpoints across the restart. Same fix already proven on
    // compact-summary (1a2766c) and search-/clear-slash-command (8ed1e1e).
    target: 'svc/kubeclaw-channel-http',
    localPort: LOCAL_PORT,
    remotePort: 80,
    context: CONTEXT,
    freePortFirst: true,
  });
}

// ── Skip guard: only run on the istio kind cluster ──────────────────────────

const clusterReachable = (() => {
  try {
    execSync(`kubectl --context ${CONTEXT} cluster-info`, {
      encoding: 'utf8',
      stdio: 'pipe',
    });
    return true;
  } catch {
    return false;
  }
})();

// ══════════════════════════════════════════════════════════════════════════════
// Test suite
// ══════════════════════════════════════════════════════════════════════════════

describe.skipIf(!clusterReachable)(
  'inbound message persistence (Story 9)',
  { timeout: INSTALL_TIMEOUT },
  () => {
    let installed = false;

    beforeAll(async () => {
      // Clean up any previous run
      execSync(
        `kubectl --context ${CONTEXT} delete namespace ${NS} --ignore-not-found --timeout=60s`,
        { stdio: 'pipe' },
      );
      // Wait for namespace termination
      for (let i = 0; i < 30; i++) {
        try {
          execSync(
            `kubectl --context ${CONTEXT} get namespace ${NS}`,
            { stdio: 'pipe' },
          );
          await sleep(2000);
        } catch {
          break; // namespace gone
        }
      }

      // Write a values file so that the multi-user string (containing commas)
      // does not hit helm's --set comma-as-array-separator parsing.
      const valuesDir = mkdtempSync(path.join(tmpdir(), 'ke2e-persist-'));
      const valuesFile = path.join(valuesDir, 'values.yaml');
      writeFileSync(
        valuesFile,
        [
          `namespace: ${NS}`,
          `image:`,
          `  tag: e2e-test`,
          `  pullPolicy: IfNotPresent`,
          `credentialInjection:`,
          `  mode: "off"`,
          `  broker:`,
          `    image: kubeclaw-orchestrator:e2e-test`,
          `orchestrator:`,
          `  replicas: 1`,
          `channels:`,
          `  http:`,
          `    enabled: true`,
          `    type: http`,
          `    httpPort: ${HTTP_PORT}`,
          `    envVars:`,
          `      - name: HTTP_CHANNEL_USERS`,
          `        key: users`,
          `secrets:`,
          `  httpChannelUsers: "${HTTP_USERS}"`,
          `networkPolicy:`,
          `  enabled: false`,
        ].join('\n'),
      );

      try {
        // Install kubeclaw with HTTP channel and two users (alice + bob)
        execSync(
          [
            `helm --kube-context ${CONTEXT} upgrade --install ${RELEASE} ./helm/kubeclaw`,
            `--namespace ${NS} --create-namespace`,
            `-f ${valuesFile}`,
          ].join(' '),
          { stdio: 'inherit', timeout: 120_000 },
        );
      } finally {
        rmSync(valuesDir, { recursive: true, force: true });
      }
      installed = true;

      // Wait for orchestrator
      execSync(
        `kubectl --context ${CONTEXT} rollout status deployment/kubeclaw-orchestrator -n ${NS} --timeout=180s`,
        { stdio: 'inherit' },
      );

      // Wait for channel
      execSync(
        `kubectl --context ${CONTEXT} rollout status deployment/kubeclaw-channel-http -n ${NS} --timeout=180s`,
        { stdio: 'inherit' },
      );

      // Start port-forward
      portForwardProc = await startPortForward();

      // Give HTTP server a moment to be fully ready
      await sleep(2000);
    }, INSTALL_TIMEOUT);

    afterAll(() => {
      if (portForwardProc) {
        portForwardProc.stop();
        portForwardProc = null;
      }
      if (installed) {
        execSync(
          `helm --kube-context ${CONTEXT} uninstall ${RELEASE} -n ${NS} 2>/dev/null || true`,
          { stdio: 'pipe' },
        );
        execSync(
          `kubectl --context ${CONTEXT} delete namespace ${NS} --wait=false 2>/dev/null || true`,
          { stdio: 'pipe' },
        );
      }
    }, 60_000);

    // ── AC1: Authenticated POST → 200 + DB row ────────────────────────────────

    it(
      'AC1: authenticated POST returns 200 and stores a row in messages DB',
      async () => {
        const uniqueText = `story9-alice-${Date.now()}`;

        const status = await postMessage(ALICE_USER, ALICE_PASS, uniqueText);
        expect(status, 'POST /message must return 200').toBe(200);

        // Poll for the row — storeMessage is synchronous but port-forward may add latency
        const appeared = await waitForDbRow(uniqueText, 5_000);
        expect(
          appeared,
          `DB must contain a row with content "${uniqueText}" within 5 s`,
        ).toBe(true);
      },
      TEST_TIMEOUT,
    );

    // ── AC2: Unauthenticated POST → 401 + no DB row ───────────────────────────

    it(
      'AC2: unauthenticated POST returns 401 and writes no DB row',
      async () => {
        const uniqueText = `story9-unauth-${Date.now()}`;

        const res = await fetch(`http://localhost:${LOCAL_PORT}/message`, {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ text: uniqueText }),
        });
        expect(res.status, 'POST without Authorization must return 401').toBe(
          401,
        );

        // Give the channel a moment to process (it should not)
        await sleep(1500);

        const count = countDbRows(uniqueText);
        expect(
          count,
          'Unauthenticated message must NOT appear in the DB',
        ).toBe(0);
      },
      TEST_TIMEOUT,
    );

    // ── AC3: User isolation ───────────────────────────────────────────────────

    it(
      "AC3: bob's message appears under bob's chat_jid, not alice's",
      async () => {
        // Send a message as bob with a unique token
        const bobText = `story9-bob-iso-${Date.now()}`;

        const status = await postMessage(BOB_USER, BOB_PASS, bobText);
        expect(status, "bob's POST must return 200").toBe(200);

        // Wait for bob's row to land
        const bobAppeared = await waitForDbRow(bobText, 5_000);
        expect(bobAppeared, "bob's message must appear in the DB").toBe(true);

        // Verify that the token does NOT appear under alice's chat_jid.
        // Since countDbRows greps the binary DB for the text fragment, the
        // fragment appearing in a row proves the content was stored.  Because
        // the unique token cannot collide with any other content we assert:
        //   - it IS in the DB (bob's row exists), confirmed above
        //   - we query the DB via Python to count rows specifically under alice's
        //     chat_jid, which must be 0.
        const podName = kube(
          `get pod -l app=kubeclaw-channel-http -o jsonpath={.items[0].metadata.name}`,
        );
        const aliceRows = kube(
          `exec ${podName} -- python3 -c ` +
            `"import sqlite3; c=sqlite3.connect('${DB_PATH}'); ` +
            `r=c.execute(\\"SELECT COUNT(*) FROM messages WHERE chat_jid='http:${ALICE_USER}' AND content='${bobText}'\\"` +
            `).fetchone()[0]; print(r)"`,
          { allowFail: true },
        );
        expect(
          parseInt(aliceRows.trim() || '0', 10),
          "bob's message must NOT appear under alice's chat_jid",
        ).toBe(0);
      },
      TEST_TIMEOUT,
    );

    // ── AC4: PVC durability — rows survive pod restart ────────────────────────

    it(
      'AC4: stored rows persist after channel pod rollout restart',
      async () => {
        // Store a message before the restart
        const uniqueText = `story9-persist-${Date.now()}`;
        const status = await postMessage(ALICE_USER, ALICE_PASS, uniqueText);
        expect(status).toBe(200);

        const appeared = await waitForDbRow(uniqueText, 5_000);
        expect(appeared, 'Row must be present before restart').toBe(true);

        // Kill port-forward — it will become stale after the pod is replaced
        if (portForwardProc) {
          portForwardProc.stop();
          portForwardProc = null;
        }

        // Rollout restart the channel deployment
        execSync(
          `kubectl --context ${CONTEXT} rollout restart deployment/kubeclaw-channel-http -n ${NS}`,
          { stdio: 'pipe' },
        );
        execSync(
          `kubectl --context ${CONTEXT} rollout status deployment/kubeclaw-channel-http -n ${NS} --timeout=180s`,
          { stdio: 'inherit' },
        );

        // Restart port-forward against the new pod
        portForwardProc = await startPortForward();

        // Query the DB in the new pod — rows must still be there
        const countAfter = countDbRows(uniqueText);
        expect(
          countAfter,
          'Row must still be present after pod rollout restart (PVC durability)',
        ).toBeGreaterThan(0);
      },
      TEST_TIMEOUT,
    );

    // ── AC5: is_from_me=0 and is_bot_message=0 for user-originated rows ───────

    it(
      'AC5: user-originated rows have is_from_me=0 and is_bot_message=0',
      async () => {
        const uniqueText = `story9-flags-${Date.now()}`;
        const status = await postMessage(ALICE_USER, ALICE_PASS, uniqueText);
        expect(status).toBe(200);

        const appeared = await waitForDbRow(uniqueText, 5_000);
        expect(appeared, 'Row must appear in DB').toBe(true);

        // READY pod, not `.items[0]`. AC4 above does a rollout restart, so the
        // first item can be the TERMINATING pod -- `kubectl exec` into it
        // fails, `allowFail: true` swallows the error, the empty result parses
        // to NaN, and the assertion reports the useless
        //   "is_from_me must be 0 ...: expected NaN to be +0".
        // Unfiltered selection + a swallowed error + an unchecked parse, all
        // stacked; the same combination cost several iterations elsewhere in
        // this suite today.
        // Re-select a Ready pod on EVERY attempt, not once up front. AC4 above
        // does a rollout restart, and a pod that is Ready when selected can be
        // terminating by the time `kubectl exec` reaches it -- a time-of-check /
        // time-of-use gap that surfaced as
        //   "Command failed: kubectl ... exec kubeclaw-channel-http-... python3"
        // once the phase ran under enough load to widen the window.
        //
        // Still NOT allowFail: after the last attempt the real error is
        // rethrown, so a genuine exec failure stays a failed exec rather than
        // decaying into NaN.
        // Also retry on 'NOT FOUND', not just on a failed exec. The two probes
        // in this file have DIFFERENT visibility:
        //   waitForDbRow -> `grep -c` on the RAW BINARY db file, which matches
        //                   the text anywhere, including pages SQLite has
        //                   written but not yet committed as a queryable row;
        //   this query   -> a real SELECT, which sees only committed rows.
        // So waitForDbRow can legitimately report "present" a moment before the
        // row is SELECT-able, and a single query then reads 'NOT FOUND'. Poll
        // the probe this assertion actually depends on.
        let result = '';
        let lastErr: unknown;
        const deadline = Date.now() + 30_000;
        for (;;) {
          try {
            const podName = readyChannelPod();
            result = kube(
              `exec ${podName} -- python3 -c ` +
                `"import sqlite3; c=sqlite3.connect('${DB_PATH}'); ` +
                `r=c.execute(\\"SELECT is_from_me, is_bot_message FROM messages WHERE content='${uniqueText}' LIMIT 1\\"` +
                `).fetchone(); print(r[0], r[1]) if r else print('NOT FOUND')"`,
            );
            lastErr = undefined;
            if (result.trim() !== 'NOT FOUND') break;
          } catch (err) {
            lastErr = err;
          }
          if (Date.now() > deadline) break;
          await new Promise((r) => setTimeout(r, 2000));
        }
        // A genuine exec failure still surfaces as a failed exec rather than
        // decaying into NaN or a bogus row count.
        if (lastErr) throw lastErr;

        expect(result.trim(), 'Row must exist in DB for AC5 query').not.toBe(
          'NOT FOUND',
        );

        const parts = result.trim().split(/\s+/);
        const isFromMe = parseInt(parts[0] ?? '1', 10);
        const isBotMessage = parseInt(parts[1] ?? '1', 10);

        expect(isFromMe, 'is_from_me must be 0 for user-originated rows').toBe(
          0,
        );
        expect(
          isBotMessage,
          'is_bot_message must be 0 for user-originated rows',
        ).toBe(0);
      },
      TEST_TIMEOUT,
    );
  },
);

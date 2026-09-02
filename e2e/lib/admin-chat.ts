/**
 * POST to the admin `/chat` endpoint, waiting out its single-flight guard.
 *
 * admin-shell.ts allows ONE in-flight chat turn per user and answers 429
 * ("Previous request still in progress") otherwise. In a full-suite run the
 * previous file's last turn is often still finishing when the next file's
 * beforeAll posts; a bare throw there aborts the whole suite and vitest files
 * every test as "skipped" (LIVE_TEST_PROGRESS.md cause 41). Retry 429 for up
 * to `waitMs`, then return whatever status arrived.
 */
export async function postChat429Retry(
  url: string,
  init: RequestInit,
  waitMs = 120_000,
): Promise<Response> {
  const deadline = Date.now() + waitMs;
  for (;;) {
    const res = await fetch(url, init);
    if (res.status !== 429 || Date.now() >= deadline) return res;
    await new Promise((r) => setTimeout(r, 3000));
  }
}

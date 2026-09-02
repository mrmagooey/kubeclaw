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
  perAttemptMs = 10_000,
): Promise<Response> {
  const deadline = Date.now() + waitMs;
  // A caller-supplied `AbortSignal.timeout(...)` is created ONCE and keeps
  // firing for every retry after it elapses -- a 429 wait longer than 10 s
  // then ended in "The operation was aborted due to timeout" (full-suite run
  // 2, telegram AC1). Give each attempt its own signal instead.
  const { signal: _ignored, ...rest } = init;
  for (;;) {
    const res = await fetch(url, {
      ...rest,
      signal: AbortSignal.timeout(perAttemptMs),
    });
    if (res.status !== 429 || Date.now() >= deadline) return res;
    await new Promise((r) => setTimeout(r, 3000));
  }
}

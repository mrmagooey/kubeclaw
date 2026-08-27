import { describe, it } from 'vitest';

describe('filesystem MCP e2e', () => {
  // The integration test in e2e/filesystem-mcp-integration.test.ts covers:
  // schema scrape, write_file/read_file round-trip via the per-group pod,
  // path traversal rejection.
  //
  // The full LLM-driven path (channel sees mcp__filesystem__read_file in
  // tool list → LLM calls it → response reaches user) requires mock-LLM
  // channel infrastructure not yet built in e2e/. Same placeholder pattern
  // as Phase B Spec 1's e2e test.
  it.todo('filesystem MCP: full LLM roundtrip via mock-LLM channel-pod');
});

import { describe, it, expect, vi } from 'vitest';

// tool-server.ts calls main() at module-load time which calls process.exit(1)
// when KUBECLAW_TOOL_JOB_ID is unset. Mock process.exit before the import
// triggers module evaluation.
vi.spyOn(process, 'exit').mockImplementation(() => undefined as never);

const {
  reconnectStrategy,
  ToolClientError,
  buildMappedRequest,
  extractResponsePath,
} = await import('./tool-server.js');

describe('reconnectStrategy', () => {
  it('returns increasing delays within 10 retries', () => {
    expect(reconnectStrategy(0)).toBe(100);
    expect(reconnectStrategy(1)).toBe(200);
    expect(reconnectStrategy(2)).toBe(400);
    expect(reconnectStrategy(5)).toBe(3200);
  });

  it('returns an Error after 10 retries', () => {
    expect(reconnectStrategy(11)).toBeInstanceOf(Error);
  });

  it('caps delay at 10 seconds', () => {
    expect(reconnectStrategy(8)).toBe(10000);
  });
});

describe('ToolClientError', () => {
  it('sets name, status, and message', () => {
    const err = new ToolClientError(400, 'bad request');
    expect(err.name).toBe('ToolClientError');
    expect(err.status).toBe(400);
    expect(err.message).toBe('Tool HTTP 400: bad request');
  });

  it('is an instance of Error', () => {
    expect(new ToolClientError(404, 'not found')).toBeInstanceOf(Error);
  });
});

describe('buildMappedRequest', () => {
  it('builds a GET request with template substitution', () => {
    const req = buildMappedRequest(
      { method: 'GET', path: '/users/{id}' },
      { id: '42' },
      8080,
    );
    expect(req.method).toBe('GET');
    expect(req.url).toBe('http://localhost:8080/users/42');
    expect(req.headers['Accept']).toBe('application/json');
    expect(req.body).toBeUndefined();
  });

  it('builds a POST request with body substitution', () => {
    const req = buildMappedRequest(
      {
        method: 'POST',
        path: '/echo',
        body: { name: '{user}', count: 5 },
      },
      { user: 'alice' },
      3000,
    );
    expect(req.method).toBe('POST');
    expect(req.headers['Content-Type']).toBe('application/json');
    expect(JSON.parse(req.body!)).toEqual({ name: 'alice', count: 5 });
  });

  it('URL-encodes path segment tokens', () => {
    const req = buildMappedRequest(
      { method: 'GET', path: '/search/{query}' },
      { query: 'hello world' },
      8080,
    );
    expect(req.url).toBe('http://localhost:8080/search/hello%20world');
  });

  it('substitutes query parameters', () => {
    const req = buildMappedRequest(
      { method: 'GET', path: '/items', query: { q: '{term}', limit: '{n}' } },
      { term: 'shoes', n: '10' },
      8080,
    );
    expect(req.url).toContain('q=shoes');
    expect(req.url).toContain('limit=10');
  });

  it('substitutes custom headers and strips CR/LF', () => {
    const req = buildMappedRequest(
      {
        method: 'GET',
        path: '/api',
        headers: { 'X-API-Key': '{key}' },
      },
      { key: 'abc\r\ndef' },
      8080,
    );
    expect(req.headers['X-API-Key']).toBe('abcdef');
  });

  it('throws when a field is missing', () => {
    expect(() =>
      buildMappedRequest({ method: 'GET', path: '/users/{id}' }, {}, 8080),
    ).toThrow('missing field');
  });
});

describe('extractResponsePath', () => {
  const json = JSON.stringify({
    data: { user: { name: 'alice', age: 30 } },
  });

  it('extracts a top-level field', () => {
    expect(extractResponsePath(json, 'data')).toBe(
      JSON.stringify({ user: { name: 'alice', age: 30 } }),
    );
  });

  it('extracts a nested field', () => {
    expect(extractResponsePath(json, 'data.user.name')).toBe('alice');
  });

  it('throws when path is not found', () => {
    expect(() => extractResponsePath(json, 'data.user.missing')).toThrow(
      'not found',
    );
  });

  it('throws on non-JSON body', () => {
    expect(() => extractResponsePath('not json', 'field')).toThrow('not JSON');
  });
});
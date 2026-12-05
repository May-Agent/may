import { afterEach, describe, expect, test } from 'bun:test';
import { removeQueueEntry, stopSession } from './chat';

const realFetch = globalThis.fetch;

afterEach(() => {
  globalThis.fetch = realFetch;
});

describe('stopSession', () => {
  test('deletes the current turn, the route the daemon serves', async () => {
    const requests: { url: string; method: string | undefined }[] = [];
    globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
      requests.push({ url: String(input), method: init?.method });
      return new Response(null, { status: 204 });
    }) as typeof fetch;

    await stopSession('s 1');

    expect(requests).toEqual([
      { url: '/api/sessions/s%201/turns/current', method: 'DELETE' },
    ]);
  });
});

describe('removeQueueEntry', () => {
  test('deletes a pending steer entry and returns updated runtime summary', async () => {
    const requests: { url: string; method: string | undefined }[] = [];
    globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
      requests.push({ url: String(input), method: init?.method });
      return new Response(JSON.stringify({ queuedCount: 0, pendingImmediate: null }), {
        status: 200,
        headers: { 'Content-Type': 'application/json' },
      });
    }) as typeof fetch;

    const updated = await removeQueueEntry('s 1', 42);

    expect(requests).toEqual([
      { url: '/api/sessions/s%201/queue/42', method: 'DELETE' },
    ]);
    expect(updated).toEqual({ queuedCount: 0, pendingImmediate: null });
  });

  test('returns null when the steer entry was already consumed (404)', async () => {
    globalThis.fetch = (async () =>
      new Response('not found', { status: 404 })) as unknown as typeof fetch;

    const updated = await removeQueueEntry('s1', 99);

    expect(updated).toBeNull();
  });
});

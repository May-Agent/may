import { describe, expect, test } from 'bun:test';
import { readFileSync } from 'node:fs';

type Handler = (event: unknown) => void;

interface Shown {
  title: string;
  options: {
    body: string;
    icon: string;
    tag: string;
    renotify: boolean;
    data: { sessionId?: string; profileId?: string };
  };
}

interface FakeResponse {
  ok: boolean;
  body: string;
  clone: () => FakeResponse;
}

function fakeResponse(body: string, ok = true): FakeResponse {
  return {
    ok,
    body,
    clone: () => fakeResponse(body, ok),
  };
}

function loadServiceWorker(fetchImpl?: (request: unknown) => Promise<FakeResponse>) {
  const handlers: Record<string, Handler> = {};
  const shown: Shown[] = [];
  const navigated: string[] = [];
  const opened: string[] = [];
  const cacheStores = new Map<string, Map<string, FakeResponse>>();
  const addedAll: string[][] = [];
  let windows: unknown[] = [];
  let skipWaitingCalled = false;
  let claimed = false;

  const keyOf = (request: unknown) =>
    typeof request === 'string' ? request : (request as { url: string }).url;

  const caches = {
    open: async (name: string) => {
      let store = cacheStores.get(name);
      if (!store) {
        store = new Map();
        cacheStores.set(name, store);
      }
      return {
        addAll: async (urls: string[]) => {
          addedAll.push(urls);
          for (const url of urls) {
            store.set(url, fakeResponse(`cached:${url}`));
          }
        },
        put: async (req: unknown, res: FakeResponse) => {
          store.set(keyOf(req), res);
        },
      };
    },
    keys: async () => [...cacheStores.keys()],
    delete: async (name: string) => cacheStores.delete(name),
    match: async (req: unknown) => {
      const k = keyOf(req);
      for (const store of cacheStores.values()) {
        if (store.has(k)) return store.get(k);
      }
      return undefined;
    },
  };

  const scope = {
    location: { origin: 'https://may.local' },
    caches,
    skipWaiting: async () => {
      skipWaitingCalled = true;
    },
    addEventListener: (type: string, handler: Handler) => {
      handlers[type] = handler;
    },
    registration: {
      showNotification: (title: string, options: Shown['options']) => {
        shown.push({ title, options });
        return Promise.resolve();
      },
    },
    clients: {
      claim: async () => {
        claimed = true;
      },
      matchAll: () => Promise.resolve(windows),
      openWindow: (path: string) => {
        opened.push(path);
        return Promise.resolve();
      },
    },
  };

  const source = readFileSync(new URL('../../public/sw.js', import.meta.url), 'utf8');
  new Function('self', 'fetch', source)(
    scope,
    fetchImpl ?? (async (req: unknown) => fakeResponse(`live:${keyOf(req)}`)),
  );

  return {
    handlers,
    shown,
    navigated,
    opened,
    cacheStores,
    addedAll,
    isSkipWaitingCalled: () => skipWaitingCalled,
    isClaimed: () => claimed,
    attach(client: unknown) {
      windows = [client];
    },
  };
}

function waitUntilOf() {
  const pending: Promise<unknown>[] = [];
  return { waitUntil: (p: Promise<unknown>) => pending.push(p), settled: () => Promise.all(pending) };
}

describe('service worker', () => {
  test('install precaches shell assets and activates cleanly', async () => {
    const sw = loadServiceWorker();
    sw.cacheStores.set('may-shell-v0', new Map([['/', fakeResponse('stale')]]));

    const installEvent = waitUntilOf();
    sw.handlers.install(installEvent);
    await installEvent.settled();

    expect(sw.isSkipWaitingCalled()).toBe(true);
    expect(sw.addedAll[0]).toContain('/manifest.webmanifest');
    expect(sw.addedAll[0]).toContain('/favicon.svg');
    expect(sw.addedAll[0]).toContain('/icon-192.png');
    expect(sw.addedAll[0]).toContain('/icon-512.png');

    const activateEvent = waitUntilOf();
    sw.handlers.activate(activateEvent);
    await activateEvent.settled();

    expect(sw.isClaimed()).toBe(true);
    expect(sw.cacheStores.has('may-shell-v0')).toBe(false);
    expect(sw.cacheStores.has('may-shell-v1')).toBe(true);
  });

  test('fetch bypasses /api/, /tunnel/, /profile/, and non-GET requests', () => {
    const sw = loadServiceWorker();
    for (const request of [
      { method: 'GET', url: 'https://may.local/api/events', mode: 'cors' },
      { method: 'GET', url: 'https://may.local/tunnel/123/index.html', mode: 'navigate' },
      { method: 'GET', url: 'https://may.local/profile/p1/artifacts/a.html', mode: 'navigate' },
      { method: 'POST', url: 'https://may.local/assets/app.js', mode: 'cors' },
    ]) {
      let intercepted = false;
      sw.handlers.fetch({
        request,
        respondWith: () => {
          intercepted = true;
        },
      });
      expect(intercepted).toBe(false);
    }
  });

  test('fetch serves hashed /assets/ cache-first and falls back to cached / when offline', async () => {
    let networkCalls = 0;
    const sw = loadServiceWorker(async (req) => {
      networkCalls += 1;
      const url = (req as { url: string }).url;
      if (url.endsWith('/offline')) {
        throw new Error('offline');
      }
      return fakeResponse(`live:${url}`);
    });

    const installEvent = waitUntilOf();
    sw.handlers.install(installEvent);
    await installEvent.settled();

    const assetReq = { method: 'GET', url: 'https://may.local/assets/index-abc.js', mode: 'cors' };
    let firstAsset: Promise<FakeResponse> | undefined;
    sw.handlers.fetch({
      request: assetReq,
      respondWith: (p: Promise<FakeResponse>) => {
        firstAsset = p;
      },
    });
    expect((await firstAsset)?.body).toBe('live:https://may.local/assets/index-abc.js');
    expect(networkCalls).toBe(1);

    let secondAsset: Promise<FakeResponse> | undefined;
    sw.handlers.fetch({
      request: assetReq,
      respondWith: (p: Promise<FakeResponse>) => {
        secondAsset = p;
      },
    });
    expect((await secondAsset)?.body).toBe('live:https://may.local/assets/index-abc.js');
    expect(networkCalls).toBe(1);

    let navFallback: Promise<FakeResponse> | undefined;
    sw.handlers.fetch({
      request: { method: 'GET', url: 'https://may.local/offline', mode: 'navigate' },
      respondWith: (p: Promise<FakeResponse>) => {
        navFallback = p;
      },
    });
    expect((await navFallback)?.body).toBe('cached:/');
  });

  test('a pushed notification names the session, carries the May icon, and states what is asked', async () => {
    const sw = loadServiceWorker();
    const event = {
      ...waitUntilOf(),
      data: {
        json: () => ({
          title: 'Fix the build',
          body: 'Approve running: make install',
          sessionId: 's1',
          profileId: 'p1',
        }),
      },
    };
    sw.handlers.push(event);
    await event.settled();
    expect(sw.shown).toEqual([
      {
        title: 'Fix the build',
        options: {
          body: 'Approve running: make install',
          icon: '/icon-192.png',
          tag: 's1',
          renotify: true,
          data: { sessionId: 's1', profileId: 'p1' },
        },
      },
    ]);
  });

  test('a click opens the session in a new window', async () => {
    const sw = loadServiceWorker();
    const event = {
      ...waitUntilOf(),
      notification: { close: () => undefined, data: { sessionId: 's 1', profileId: 'p1' } },
    };
    sw.handlers.notificationclick(event);
    await event.settled();
    expect(sw.opened).toEqual(['/p/p1/s/s%201']);
  });

  test('a click brings an open window to the session', async () => {
    const sw = loadServiceWorker();
    const focused: string[] = [];
    const client = {
      focus: () => {
        focused.push('focus');
        return Promise.resolve(client);
      },
      navigate: (path: string) => {
        sw.navigated.push(path);
        return Promise.resolve(client);
      },
    };
    sw.attach(client);
    const event = {
      ...waitUntilOf(),
      notification: { close: () => undefined, data: { sessionId: 's1', profileId: 'p1' } },
    };
    sw.handlers.notificationclick(event);
    await event.settled();
    expect(sw.navigated).toEqual(['/p/p1/s/s1']);
    expect(focused).toEqual(['focus']);
    expect(sw.opened).toEqual([]);
  });
});

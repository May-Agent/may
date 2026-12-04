// Service worker for May Web UI:
// - caches the static app shell for PWA installability and offline fallback
//   while never intercepting /api/, /tunnel/, or /profile/ requests;
// - displays daemon push notifications with the May icon and focuses or opens
//   the referenced session when clicked.

const CACHE_NAME = 'may-shell-v1';
const SHELL_URLS = [
  '/',
  '/manifest.webmanifest',
  '/favicon.svg',
  '/icon-192.png',
  '/icon-512.png',
  '/apple-touch-icon.png',
];

function isBypassedPath(pathname) {
  return (
    pathname.startsWith('/api/') ||
    pathname === '/api' ||
    pathname.startsWith('/tunnel/') ||
    pathname === '/tunnel' ||
    pathname.startsWith('/profile/') ||
    pathname === '/profile'
  );
}

self.addEventListener('install', (event) => {
  event.waitUntil(
    (async () => {
      if (self.caches) {
        const cache = await self.caches.open(CACHE_NAME);
        await cache.addAll(SHELL_URLS).catch(() => undefined);
      }
      if (typeof self.skipWaiting === 'function') {
        await self.skipWaiting();
      }
    })(),
  );
});

self.addEventListener('activate', (event) => {
  event.waitUntil(
    (async () => {
      if (self.caches) {
        const keys = await self.caches.keys();
        await Promise.all(
          keys.filter((key) => key !== CACHE_NAME).map((key) => self.caches.delete(key)),
        );
      }
      if (self.clients && typeof self.clients.claim === 'function') {
        await self.clients.claim();
      }
    })(),
  );
});

self.addEventListener('fetch', (event) => {
  const { request } = event;
  if (!request || request.method !== 'GET') return;

  const url = new URL(request.url);
  if (self.location && url.origin !== self.location.origin) return;
  if (isBypassedPath(url.pathname)) return;

  if (request.mode === 'navigate') {
    event.respondWith(
      (async () => {
        try {
          const response = await fetch(request);
          if (response && response.ok && self.caches) {
            const cache = await self.caches.open(CACHE_NAME);
            await cache.put('/', response.clone());
          }
          return response;
        } catch (error) {
          if (self.caches) {
            const cached = await self.caches.match('/');
            if (cached) return cached;
          }
          throw error;
        }
      })(),
    );
    return;
  }

  if (url.pathname.startsWith('/assets/')) {
    event.respondWith(
      (async () => {
        if (self.caches) {
          const cached = await self.caches.match(request);
          if (cached) return cached;
        }
        const response = await fetch(request);
        if (response && response.ok && self.caches) {
          const cache = await self.caches.open(CACHE_NAME);
          await cache.put(request, response.clone());
        }
        return response;
      })(),
    );
    return;
  }

  if (SHELL_URLS.includes(url.pathname)) {
    event.respondWith(
      (async () => {
        try {
          const response = await fetch(request);
          if (response && response.ok && self.caches) {
            const cache = await self.caches.open(CACHE_NAME);
            await cache.put(request, response.clone());
          }
          return response;
        } catch (error) {
          if (self.caches) {
            const cached = await self.caches.match(request);
            if (cached) return cached;
          }
          throw error;
        }
      })(),
    );
  }
});

self.addEventListener('push', (event) => {
  if (!event.data) return;
  const payload = event.data.json();
  event.waitUntil(
    self.registration.showNotification(payload.title, {
      body: payload.body,
      icon: '/icon-192.png',
      tag: payload.sessionId ?? payload.notificationId,
      renotify: true,
      data: { sessionId: payload.sessionId, profileId: payload.profileId },
    }),
  );
});

function sessionPath({ sessionId, profileId }) {
  if (!sessionId || !profileId) return '/';
  return `/p/${encodeURIComponent(profileId)}/s/${encodeURIComponent(sessionId)}`;
}

self.addEventListener('notificationclick', (event) => {
  event.notification.close();
  const path = sessionPath(event.notification.data ?? {});
  event.waitUntil(
    (async () => {
      const clients = await self.clients.matchAll({
        type: 'window',
        includeUncontrolled: true,
      });
      const existing = clients.find((c) => 'focus' in c);
      if (existing) {
        const navigated = await existing.navigate(path);
        return (navigated ?? existing).focus();
      }
      return self.clients.openWindow(path);
    })(),
  );
});

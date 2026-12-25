const CACHE_NAME = 'dockliner-v3';
const SHELL_ASSETS = [
  '/static/css/root.css',
  '/static/css/components.css',
  '/static/css/nav.css',
  '/static/js/common.js',
  '/static/img/icon.svg'
];

self.addEventListener('install', e => {
  e.waitUntil(
    caches.open(CACHE_NAME).then(cache => cache.addAll(SHELL_ASSETS)).catch(() => {})
  );
  self.skipWaiting();
});

self.addEventListener('activate', e => {
  e.waitUntil(
    caches.keys().then(keys => Promise.all(keys.filter(k => k !== CACHE_NAME).map(k => caches.delete(k))))
  );
  self.clients.claim();
});

self.addEventListener('fetch', e => {
  const req = e.request;
  if (req.method !== 'GET') return;
  const url = new URL(req.url);
  // Never touch other origins, the API (live data, SSE log streams) or event streams.
  if (url.origin !== self.location.origin) return;
  if (url.pathname.startsWith('/api/')) return;
  if ((req.headers.get('accept') || '').includes('text/event-stream')) return;

  // Static assets: network first, cached copy when offline.
  if (url.pathname.startsWith('/static/')) {
    e.respondWith(
      fetch(req)
        .then(res => {
          if (res.ok) {
            const clone = res.clone();
            caches.open(CACHE_NAME).then(c => c.put(req, clone)).catch(() => {});
          }
          return res;
        })
        .catch(() => caches.match(req))
    );
    return;
  }

  // Pages are never kept: they show projects and settings, also after logging out.
  if (req.mode === 'navigate') {
    e.respondWith(fetch(req).catch(() => new Response(
      '<!doctype html><meta name="viewport" content="width=device-width"><title>DockLiner</title><body style="background:#0b101a;color:#cbd5e1;font:16px system-ui;display:grid;place-items:center;min-height:90vh;text-align:center"><div><h1 style="font-size:20px">No connection to DockLiner</h1><p>The server or your internet is not reachable.</p><button onclick="location.reload()" style="padding:10px 18px;font:inherit">Try again</button></div>',
      {status: 503, headers: {'Content-Type': 'text/html; charset=utf-8'}})));
  }
});

// ---------- alerts ----------
self.addEventListener('push', e => {
  let d = {};
  try { d = e.data.json(); } catch (x) {}
  e.waitUntil(self.registration.showNotification(d.title || 'DockLiner', {
    body: d.body || '', tag: d.tag || undefined, renotify: !!d.tag, icon: '/static/img/icon-192.png', badge: '/static/img/badge.png', data: { url: d.url || '/alerts' }
  }));
});
self.addEventListener('notificationclick', e => {
  e.notification.close();
  const url = new URL(e.notification.data.url, self.location.origin);
  e.waitUntil(clients.matchAll({ type: 'window' }).then(async all => {
    const open = all.find(c => new URL(c.url).origin === url.origin);
    if (!open) return clients.openWindow(url.href);
    await open.focus();
    return open.navigate(url.href).catch(() => clients.openWindow(url.href));
  }));
});

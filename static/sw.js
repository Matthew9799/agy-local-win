const CACHE = "agy-local-v85";
const SHELL = [
  "/",
  "/static/css/tokens.css?v=85",
  "/static/css/primitives.css?v=85",
  "/static/css/layout.css?v=85",
  "/static/css/chat.css?v=85",
  "/static/css/markdown.css?v=85",
  "/static/css/activity.css?v=85",
  "/static/css/composer.css?v=85",
  "/static/css/drawer.css?v=85",
  "/static/css/modals.css?v=85",
  "/static/css/responsive.css?v=85",
  "/static/js/core.js?v=85",
  "/static/js/markdown.js?v=85",
  "/static/js/auth.js?v=85",
  "/static/js/context-pill.js?v=85",
  "/static/js/models.js?v=85",
  "/static/js/conversations.js?v=85",
  "/static/js/attachments.js?v=85",
  "/static/js/tools-ui.js?v=85",
  "/static/js/messages.js?v=85",
  "/static/js/streaming.js?v=85",
  "/static/js/composer.js?v=85",
  "/static/js/drawers.js?v=85",
  "/static/js/subagents.js?v=85",
  "/static/js/workflows.js?v=85",
  "/static/js/settings.js?v=85",
  "/static/js/desktop-engine.js?v=85",
  "/static/app.js?v=85",
  "/static/manifest.json?v=23",
];

self.addEventListener("install", (ev) => {
  ev.waitUntil(caches.open(CACHE).then((c) => c.addAll(SHELL)).then(() => self.skipWaiting()));
});

self.addEventListener("activate", (ev) => {
  ev.waitUntil(
    caches.keys().then((keys) => Promise.all(keys.filter((k) => k !== CACHE).map((k) => caches.delete(k))))
      .then(() => self.clients.claim())
  );
});

self.addEventListener("fetch", (ev) => {
  const url = new URL(ev.request.url);
  if (ev.request.method !== "GET" || url.pathname.startsWith("/api/")) return;
  const isNavShell = url.origin === self.location.origin && (ev.request.mode === "navigate" || url.pathname === "/");
  const cacheKey = isNavShell ? "/" : ev.request;
  // Cache-first for immutable vendored libraries and icons
  if (url.pathname.startsWith("/static/vendor/") || url.pathname.endsWith(".png") || url.pathname.endsWith(".ico") || url.pathname.endsWith(".svg")) {
    ev.respondWith(
      caches.match(cacheKey).then((cached) => {
        if (cached) return cached;
        return fetch(ev.request).then((res) => {
          if (res.ok && url.origin === self.location.origin) {
            const clone = res.clone();
            caches.open(CACHE).then((c) => c.put(cacheKey, clone));
          }
          return res;
        });
      })
    );
    return;
  }
  ev.respondWith(
    fetch(ev.request)
      .then((res) => {
        if (res.ok && url.origin === self.location.origin) {
          const clone = res.clone();
          caches.open(CACHE).then((c) => c.put(cacheKey, clone));
        }
        return res;
      })
      .catch(() => caches.match(cacheKey))
  );
});

self.addEventListener("push", (ev) => {
  let data = { title: "Antigravity Local", body: "New update", url: "/", tag: "agy" };
  try {
    if (ev.data) data = { ...data, ...ev.data.json() };
  } catch {
    if (ev.data) data.body = ev.data.text();
  }
  ev.waitUntil(
    self.registration.showNotification(data.title || "Antigravity Local", {
      body: data.body || "",
      icon: "/apple-touch-icon.png?v=23",
      badge: "/static/icon-192.png?v=23",
      tag: data.tag || "agy",
      renotify: true,
      data: { url: data.url || "/" },
    })
  );
});

self.addEventListener("message", (ev) => {
  if (ev.data && ev.data.type === "PURGE_CACHE") {
    ev.waitUntil(caches.keys().then((keys) => Promise.all(keys.map((k) => caches.delete(k)))));
  }
});

self.addEventListener("notificationclick", (ev) => {
  ev.notification.close();
  const rawUrl = (ev.notification.data && ev.notification.data.url) || "/";
  let targetUrl = "/";
  try {
    const parsed = new URL(String(rawUrl), self.location.origin);
    if (parsed.origin === self.location.origin) {
      targetUrl = parsed.pathname + parsed.search + parsed.hash;
    }
  } catch {
    targetUrl = "/";
  }
  ev.waitUntil(
    self.clients.matchAll({ type: "window", includeUncontrolled: true }).then((clients) => {
      for (const c of clients) {
        let sameOrigin = false;
        try { sameOrigin = new URL(c.url).origin === self.location.origin; } catch {}
        if (sameOrigin && "focus" in c) {
          if (typeof c.navigate === "function" && targetUrl && !c.url.endsWith(targetUrl)) {
            return c.navigate(targetUrl).then(() => c.focus()).catch(() => c.focus());
          }
          return c.focus();
        }
      }
      if (self.clients.openWindow) return self.clients.openWindow(targetUrl);
    })
  );
});

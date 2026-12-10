const CACHE = "agy-local-v72";
const SHELL = ["/", "/static/styles.css?v=72", "/static/app.js?v=72", "/static/manifest.json?v=23"];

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
  // Cache-first for immutable vendored libraries and icons
  if (url.pathname.startsWith("/static/vendor/") || url.pathname.endsWith(".png") || url.pathname.endsWith(".ico") || url.pathname.endsWith(".svg")) {
    ev.respondWith(
      caches.match(ev.request).then((cached) => {
        if (cached) return cached;
        return fetch(ev.request).then((res) => {
          if (res.ok && url.origin === self.location.origin) {
            const clone = res.clone();
            caches.open(CACHE).then((c) => c.put(ev.request, clone));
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
          caches.open(CACHE).then((c) => c.put(ev.request, clone));
        }
        return res;
      })
      .catch(() => caches.match(ev.request))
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
  const targetUrl = (ev.notification.data && ev.notification.data.url) || "/";
  ev.waitUntil(
    self.clients.matchAll({ type: "window", includeUncontrolled: true }).then((clients) => {
      for (const c of clients) {
        if (c.url.includes(self.location.origin) && "focus" in c) {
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

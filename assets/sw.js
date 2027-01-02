// Shows the notifications HighWest sends to this phone, and a page that says so when there is no
// connection. That page is written here: nothing is kept, and every other page comes from HighWest.
const OFFLINE = `<!doctype html>
<html lang="en"><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<title>You're offline · HighWest</title>
<style>:root{color-scheme:light dark}body{display:grid;place-content:center;justify-items:center;gap:12px;min-height:90vh;margin:0;padding:16px;font:16px/24px system-ui,sans-serif;text-align:center}h1{margin:0;font-size:24px}p{margin:0}a{margin-top:8px;padding:10px 20px;border-radius:6px;background:#e39b2d;color:#1c1100;text-decoration:none;font-weight:500}</style>
<h1>You're offline</h1><p>HighWest can't be reached. Check your connection, then try again.</p><a href="">Try again</a></html>`;
const headers = { "content-type": "text/html; charset=utf-8", "cache-control": "no-store" };

self.addEventListener("install", () => { self.skipWaiting(); });
self.addEventListener("fetch", (event) => {
  const { request } = event;
  if (request.mode !== "navigate" || request.method !== "GET") return;
  event.respondWith(fetch(request).catch(() => new Response(OFFLINE, { status: 503, headers })));
});
self.addEventListener("push", (event) => {
  let said = {};
  try { said = event.data.json(); } catch { /* A phone must show something for every push. */ }
  event.waitUntil(Promise.allSettled([
    self.registration.showNotification(said.title || "HighWest", {
      body: said.body || "",
      tag: said.tag,
      renotify: Boolean(said.tag),
      data: said.url || "/today",
    }),
    "waiting" in said && self.navigator.setAppBadge?.(said.waiting),
    // Tells HighWest this person is still signed in here, so reading notifications keeps them on.
    fetch("/phone/state"),
  ]));
});
self.addEventListener("pushsubscriptionchange", (event) => {
  const old = event.oldSubscription;
  // Without the old one HighWest can't tell whose it is; app.js puts it right at the next opening.
  if (!old) return;
  event.waitUntil((async () => {
    const { endpoint, keys } = (event.newSubscription || await self.registration.pushManager.subscribe(old.options)).toJSON();
    await fetch("/phone/renew", { method: "POST", body: new URLSearchParams({ old: old.endpoint, endpoint, ...keys }) });
  })());
});
self.addEventListener("notificationclick", (event) => {
  event.notification.close();
  const url = new URL(event.notification.data, self.location.origin);
  event.waitUntil((async () => {
    const pages = await self.clients.matchAll({ type: "window", includeUncontrolled: true });
    const open = pages.find((page) => new URL(page.url).pathname === url.pathname);
    if (!open) return self.clients.openWindow(url.href);
    open.postMessage("news");
    return open.focus();
  })());
});

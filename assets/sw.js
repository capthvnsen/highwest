// Shows the notifications HighWest sends to this phone. It answers no request and keeps nothing.
self.addEventListener("install", () => { self.skipWaiting(); });
self.addEventListener("push", (event) => {
  let said = {};
  try { said = event.data.json(); } catch { /* A phone must show something for every push. */ }
  event.waitUntil(self.registration.showNotification(said.title || "HighWest", {
    body: said.body || "",
    tag: said.tag,
    renotify: Boolean(said.tag),
    data: said.url || "/conversations",
  }));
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

// HighWest on a phone: its worker, the number on its icon, and notifications put right again when
// the phone lost them. `hw-phone` is the address this phone was turned on with.
window.hwPhone = (() => {
  const kept = {
    get(key) { try { return localStorage.getItem(key); } catch { return null; } },
    set(key, value) { try { localStorage.setItem(key, value); } catch {} },
    drop(key) { try { localStorage.removeItem(key); } catch {} },
  };
  const home = navigator.standalone === true || matchMedia("(display-mode: standalone)").matches;
  const small = matchMedia("(pointer: coarse)").matches;
  const worker = navigator.serviceWorker;
  const able = Boolean(worker) && "PushManager" in window && "Notification" in window;
  // `on` has the addresses that still work. Any other, or one made under another key, is replaced.
  const subscribe = async (key, on) => {
    await worker.register("/sw.js");
    const { pushManager } = await worker.ready;
    let here = await pushManager.getSubscription();
    if (here && !on[here.endpoint]) here = await here.unsubscribe() && null;
    here ||= await pushManager.subscribe({ userVisibleOnly: true, applicationServerKey: key });
    const { endpoint, keys } = here.toJSON();
    return { endpoint, p256dh: keys.p256dh, auth: keys.auth };
  };

  const look = async () => {
    const answer = await fetch("/phone/state");
    if (!answer.ok) return;
    const { waiting, key, on } = await answer.json();
    navigator.setAppBadge?.(waiting).catch(() => {});
    if (!able || !key) return;
    const before = kept.get("hw-phone");
    const here = (await (await worker.getRegistration("/"))?.pushManager.getSubscription())?.endpoint;
    const old = before in on ? before : here;
    if (!(old in on)) {
      // Never on here, or signed out or turned off elsewhere since. "Not now" or off here stays so.
      const invite = document.querySelector("[data-invite]");
      if (home && invite && Notification.permission !== "denied" && (before || !kept.get("hw-invite"))) invite.hidden = false;
      return;
    }
    if (Notification.permission !== "granted") return;
    if (here !== old || !on[old]) {
      const fresh = await subscribe(key, on);
      const saved = await fetch("/phone/renew", { method: "POST", body: new URLSearchParams({ old, ...fresh }) });
      if (saved.ok) kept.set("hw-phone", fresh.endpoint);
    } else kept.set("hw-phone", old);
  };

  if (worker && (home || small)) worker.register("/sw.js").catch(() => {});
  if (home || kept.get("hw-phone")) {
    let busy = false;
    const open = async () => {
      if (busy || document.hidden) return;
      busy = true;
      try { await look(); } catch { /* No connection: the next opening looks again. */ }
      busy = false;
    };
    open();
    // A phone brings the app back without loading its page again.
    document.addEventListener("visibilitychange", open);
  }
  return { kept, home, small, able, subscribe };
})();

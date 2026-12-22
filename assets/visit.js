// HighWest: tells the business when someone who sent one of its forms comes back. Nothing is kept
// in the browser before a form is sent, and nothing at all under a do-not-track signal.
(() => {
  try {
    const nav = navigator, key = "hw_visit";
    if (nav.globalPrivacyControl || nav.doNotTrack === "1") return;
    const home = new URL(document.currentScript.src).origin;
    const known = localStorage.getItem(key);
    if (known) {
      fetch(home + "/visit", {
        method: "POST", body: known, mode: "no-cors", credentials: "omit",
        referrerPolicy: "no-referrer", keepalive: true,
      }).catch(() => {});
    }
    // Fires as a form's fields are gathered, so the page's own form is never changed.
    document.addEventListener("formdata", (event) => {
      try {
        if (!(event.target.getAttribute("action") || "").startsWith(home + "/f/")) return;
        let token = localStorage.getItem(key);
        if (!token) {
          token = Array.from(crypto.getRandomValues(new Uint8Array(32)), (b) => b.toString(16).padStart(2, "0")).join("");
          localStorage.setItem(key, token);
        }
        event.formData.set(key, token);
      } catch {}
    });
  } catch {}
})();

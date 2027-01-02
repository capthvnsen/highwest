// Test copy only: can this phone hold a call in the browser? Every step is timed and logged.
const at = (id) => document.getElementById(id);
const t0 = performance.now();
const lines = [];
let client, call, mic, ended, pressed;
const say = (words) => {
  lines.push(`${Math.round(performance.now() - t0)} ${words}`);
  at("log").textContent = lines.slice(-12).join("\n");
};
const post = (what, body) => fetch(`/settings/cx/phone/${what}`, { method: "POST", keepalive: true, body: new URLSearchParams(body || {}) });
const report = () => post("log", { log: lines.join("\n") }).catch(() => {});
say(`standalone ${matchMedia("(display-mode: standalone)").matches} ${navigator.userAgent}`);
document.addEventListener("visibilitychange", () => { say(`page ${document.visibilityState}`); report(); });
const over = (why) => {
  if (ended) return;
  ended = true;
  call = null;
  say(`over: ${why}`);
  at("state").textContent = `Call over (${why}).`;
  at("hang").hidden = true;
  at("go").hidden = false;
  mic?.getTracks().forEach((t) => t.stop());
  client?.disconnect();
  report();
};
at("go").addEventListener("click", async () => {
  ended = false;
  pressed = performance.now();
  at("go").hidden = true;
  at("state").textContent = "Connecting…";
  try {
    mic = await navigator.mediaDevices.getUserMedia({ audio: true });
    say("microphone allowed");
    for (const track of mic.getTracks()) {
      track.onmute = () => say("microphone muted by the phone");
      track.onunmute = () => say("microphone back");
      track.onended = () => say("microphone taken away");
    }
    navigator.wakeLock?.request("screen").then(() => say("screen kept on"), (e) => say(`screen not kept on: ${e.name}`));
    const res = await post("token");
    if (!res.ok) return over(`no token ${res.status}`);
    const TelnyxRTC = window.TelnyxWebRTC.TelnyxRTC;
    client = new TelnyxRTC({ login_token: await res.text() });
    client.remoteElement = "far";
    client.on("telnyx.error", (e) => say(`error ${e?.error?.code} ${e?.error?.message}`));
    client.on("telnyx.ready", async () => {
      if (call) return say("signed in again");
      call = true;
      say("signed in");
      const rung = await post("ring");
      say(`call asked for: ${rung.status}`);
      if (!rung.ok) { say(await rung.text()); over("could not start"); }
    });
    client.on("telnyx.notification", (n) => {
      if (n.type !== "callUpdate") return;
      say(`call ${n.call.state}`);
      if (n.call.state === "ringing") { call = n.call; call.answer(); }
      if (n.call.state === "active") {
        say(`talking ${Math.round(performance.now() - pressed)} ms after the tap`);
        at("state").textContent = "You're on the call. Say hello.";
        at("hang").hidden = false;
      }
      if (n.call.state === "hangup" || n.call.state === "destroy") { over(n.call.cause || "ended"); }
    });
    client.connect();
  } catch (e) {
    over(`${e.name}: ${e.message}`);
  }
});
at("hang").addEventListener("click", () => call?.hangup?.());
at("later").addEventListener("click", async () => {
  const res = await post("push");
  at("state").textContent = res.ok ? "Lock your phone now. It rings in 12 seconds." : await res.text();
});

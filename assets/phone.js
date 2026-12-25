// "Add photo" opens the picker, makes the photo small enough for a text and adds it. Without
// this script the picker and the button stand side by side and the server says when it is too big.
document.querySelectorAll("[data-photo]").forEach((box) => {
  const [file, button] = box.children;
  const small = async (photo) => {
    if (photo.type === "image/gif") return photo;
    const image = await createImageBitmap(photo);
    // Drawn again, so where it was taken stays on the phone. Carriers take about 600 KB for sure.
    for (const [side, quality] of [[1600, 0.8], [1200, 0.7], [800, 0.6]]) {
      const scale = Math.min(1, side / Math.max(image.width, image.height));
      const canvas = document.createElement("canvas");
      canvas.width = Math.max(1, Math.round(image.width * scale));
      canvas.height = Math.max(1, Math.round(image.height * scale));
      const pen = canvas.getContext("2d");
      pen.fillStyle = "#fff";
      pen.fillRect(0, 0, canvas.width, canvas.height);
      pen.drawImage(image, 0, 0, canvas.width, canvas.height);
      const made = await new Promise((done) => { canvas.toBlob(done, "image/jpeg", quality); });
      if (made && (made.size < 600_000 || side === 800)) return new File([made], "photo.jpg", { type: made.type });
    }
    return photo;
  };
  file.hidden = true;
  button.addEventListener("click", (event) => {
    if (file.files.length) return;
    event.preventDefault();
    file.click();
  });
  file.addEventListener("change", async () => {
    if (!file.files.length || button.getAttribute("aria-busy")) return;
    button.setAttribute("aria-busy", "true");
    button.textContent = "Adding photo…";
    try {
      const chosen = new DataTransfer();
      chosen.items.add(await small(file.files[0]));
      file.files = chosen.files;
    } catch {
      // Not one this browser can draw: the server says what to choose.
    }
    file.form.requestSubmit(button);
  });
});

// hw.js sends forms without their files, so the browser sends the ones with a photo itself.
document.addEventListener("submit", (event) => {
  if (event.submitter?.formEnctype === "multipart/form-data") event.target.dataset.native = "";
}, true);

// Turning notifications on for this phone. Without what this needs, the page shows only the steps.
const alerts = document.querySelector("[data-phone]");
if (alerts && "serviceWorker" in navigator && "PushManager" in window && "Notification" in window) {
  const say = alerts.querySelector("[role=status]");
  const button = alerts.querySelector("button");
  const known = JSON.parse(alerts.dataset.on);
  const packed = (buffer) => btoa(String.fromCharCode(...new Uint8Array(buffer))).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
  const blocked = () => { say.textContent = "Notifications are blocked. Allow them for HighWest in this phone's settings, then open this page again."; };
  const look = async () => {
    const worker = await navigator.serviceWorker.getRegistration("/");
    const here = await worker?.pushManager.getSubscription();
    const on = here && here.endpoint in known;
    if (Notification.permission === "denied") return blocked();
    say.textContent = on ? "Notifications are on for this phone." : "Notifications are off for this phone.";
    button.textContent = on ? "Save" : "Turn on notifications";
    alerts.elements.words.checked = Boolean(on && known[here.endpoint]);
    button.hidden = false;
  };
  look();
  alerts.addEventListener("submit", async (event) => {
    event.preventDefault();
    if (button.getAttribute("aria-busy")) return;
    button.setAttribute("aria-busy", "true");
    try {
      if (await Notification.requestPermission() !== "granted") return blocked();
      await navigator.serviceWorker.register("/sw.js");
      const { pushManager } = await navigator.serviceWorker.ready;
      const key = alerts.dataset.phone;
      let here = await pushManager.getSubscription();
      // Made under another key, or dropped here before: a new one takes its place.
      if (here && !(here.endpoint in known)) here = await here.unsubscribe() && null;
      here ||= await pushManager.subscribe({ userVisibleOnly: true, applicationServerKey: key });
      alerts.elements.endpoint.value = here.endpoint;
      for (const name of ["p256dh", "auth"]) alerts.elements[name].value = packed(here.getKey(name));
      alerts.submit();
    } catch {
      say.textContent = "This phone couldn't turn notifications on. Check your connection and try again.";
    } finally {
      button.removeAttribute("aria-busy");
    }
  });
}

// A notification for the conversation already open was tapped: show what came, unless they are typing.
navigator.serviceWorker?.addEventListener("message", () => {
  const typing = [...document.querySelectorAll("textarea")].some((box) => box.value !== box.defaultValue);
  if (!typing) location.reload();
});
navigator.serviceWorker?.startMessages();

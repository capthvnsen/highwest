// Editor extras; everything works without them.
(() => {
  const page = document.querySelector(".flow-page");
  if (!page) return;
  // Autosave on: Save buttons stand down.
  page.classList.add("saves");
  const where = `hw-flow:${location.pathname}`;

  let timer = 0;
  let changed = null;
  let running = Promise.resolve(true);
  let busy = 0;
  let reload = false;
  // An autosave unanswered this long is lost, so nothing waits behind it.
  const GIVE_UP_MS = 15_000;
  const UNREACHED = "Couldn't reach the server, so your change may not have saved.";
  const unsent = new Set(); // not got through
  const refresh = async () => {
    const response = await fetch(location.href, { credentials: "same-origin", signal: AbortSignal.timeout(GIVE_UP_MS) });
    if (!response.ok) return;
    const next = new DOMParser().parseFromString(await response.text(), "text/html");
    for (const part of document.querySelectorAll("[data-live]")) {
      const fresh = next.querySelector(`[data-live="${part.dataset.live}"]`);
      // Never over the box in use or unsaved typing.
      if (!fresh || [document.activeElement, changed, ...unsent].some((held) => part.contains(held))) continue;
      const canvas = part.querySelector("[data-canvas]");
      const at = canvas && [canvas.scrollLeft, canvas.scrollTop];
      part.replaceWith(fresh);
      if (at) setUp(fresh.querySelector("[data-canvas]"), at);
    }
  };
  const send = async (form) => {
    const status = form.querySelector("[data-save-status]");
    const say = (text) => { if (status) status.textContent = text; };
    say("Saving");
    page.querySelector("p.notice[role=status]")?.remove();
    hwDraft.keep(form);
    unsent.add(form);
    try {
      const body = new URLSearchParams(new FormData(form));
      const response = await fetch(form.getAttribute("action"), {
        method: "POST",
        body,
        headers: { "x-hw-auto": "1" },
        credentials: "same-origin",
        signal: AbortSignal.timeout(GIVE_UP_MS),
      });
      const ours = response.headers.get("x-highwest");
      // From in front of HighWest, and not about signing in.
      if (!ours && (response.status >= 500 || response.status === 413 || response.status === 429)) {
        say(UNREACHED);
        form.classList.add("unsaved");
        return false;
      }
      if (response.status === 401 || !ours) {
        hwDraft.keep(form, true);
        unsent.delete(form);
        location.reload();
        return false;
      }
      hwDraft.drop();
      if (!response.ok) {
        const html = new DOMParser().parseFromString(await response.text(), "text/html");
        say(`Not saved. ${html.querySelector("[data-refusal]")?.textContent ?? ""}`);
        form.classList.add("unsaved");
        reload = false;
        return false;
      }
      form.classList.remove("unsaved");
      unsent.delete(form);
      // Else a changed address would seal it again.
      for (const box of form.querySelectorAll("[type=password]")) {
        if (box.value && box.value === body.get(box.name) && box !== document.activeElement) [box.value, box.placeholder] = ["", "Saved"];
      }
      if (form.elements.seen) form.elements.seen.value = response.headers.get("x-hw-seen");
      say(form.elements.seen ? "Draft saved" : "Saved");
      if (reload && !changed && !unsent.size) {
        const to = new URL(location.href);
        if (reload === "blank") to.searchParams.set("added", 2);
        history.replaceState(null, "", to);
        location.reload();
      } else await refresh().catch(() => {});
      return true;
    } catch (error) {
      say(error.name === "TimeoutError" ? UNREACHED : "Not saved");
      form.classList.add("unsaved");
      return false;
    }
  };
  const flush = () => {
    clearTimeout(timer);
    const form = changed;
    if (!form) return running;
    changed = null;
    unsent.add(form);
    busy++;
    running = running.then(() => send(form)).finally(() => busy--);
    return running;
  };
  const typed = (event) => {
    const form = event.target.form;
    if (form?.dataset.guard !== undefined) unsent[event.target.value ? "add" : "delete"](form);
    if (!form?.matches("[data-autosave]")) return;
    if (changed !== form) flush();
    changed = form;
    if (event.type === "change" && event.target.matches("[data-reload]")) reload = event.target.dataset.reload || true;
    clearTimeout(timer);
    // Never seal a half typed value or address.
    if (event.type === "change" || !event.target.matches("[data-late]")) timer = setTimeout(flush, 700);
  };
  document.addEventListener("input", typed);
  document.addEventListener("change", typed);
  // A new step shows problems once a box is left and saved.
  document.addEventListener("focusout", (event) => {
    const body = page.querySelector(".just-added");
    if (body && event.target.matches("input, select, textarea")) flush().then(() => body.classList.remove("just-added"));
  });
  document.addEventListener("click", (event) => {
    const link = event.target.closest?.("a[href]");
    if (!link || event.defaultPrevented || event.button || event.metaKey || event.ctrlKey || event.shiftKey) return;
    if (link.dataset.zoom) {
      event.preventDefault();
      const z = size();
      setZoom(link.dataset.zoom === "fit" ? 0 : Math.min(100, Math.max(50, (z || (link.dataset.zoom === "in" ? 100 : 50)) + (link.dataset.zoom === "in" ? 25 : z ? -25 : 0))));
      return;
    }
    if (!changed && !busy) return;
    event.preventDefault();
    flush().then((saved) => { if (saved) location.href = link.getAttribute("href"); });
  });
  document.addEventListener("submit", (event) => {
    const form = event.target;
    // `data-first`: a refusal must not redraw typing away.
    if (event.submitter?.dataset.first !== undefined) { if (unsent.has(form)) changed = form; }
    else if (changed === form) { changed = null; clearTimeout(timer); }
    // hw.js takes it from here.
    if (!changed && !busy) { unsent.delete(form); return; }
    event.preventDefault();
    event.stopImmediatePropagation();
    const button = event.submitter;
    flush().then((saved) => { if (saved) form.requestSubmit(button); });
  }, true);
  addEventListener("beforeunload", (event) => { if (changed || unsent.size) event.preventDefault(); });

  const size = () => Number(hwStore.get(`${where}:zoom`) ?? new URLSearchParams(location.search).get("zoom")?.replace("fit", "0") ?? 100);
  const draw = (svg, z) => {
    const [, , width, height] = svg.getAttribute("viewBox").split(" ").map(Number);
    svg.classList.toggle("fit", !z);
    svg.setAttribute("width", width * (z || 100) / 100);
    svg.setAttribute("height", height * (z || 100) / 100);
  };
  const setZoom = (z) => {
    hwStore.set(`${where}:zoom`, z);
    const svg = document.querySelector(".flow-svg");
    if (svg) draw(svg, z);
  };
  function setUp(canvas, at) {
    if (!canvas) return;
    const svg = canvas.querySelector("svg");
    draw(svg, size());
    [canvas.scrollLeft, canvas.scrollTop] = at;
    canvas.querySelector("a[aria-current]")?.scrollIntoView({ block: "nearest", inline: "nearest" });
    canvas.addEventListener("scroll", () => hwStore.set(`${where}:at`, `${canvas.scrollLeft},${canvas.scrollTop}`));
    canvas.addEventListener("wheel", (event) => {
      if (!event.ctrlKey) return;
      event.preventDefault();
      setZoom(Math.round(Math.min(100, Math.max(50, (size() || 100) - event.deltaY / 2))));
    }, { passive: false });
    canvas.addEventListener("pointerdown", (event) => {
      if (event.pointerType !== "mouse" || event.button || event.target.closest("a, button")) return;
      canvas.setPointerCapture(event.pointerId);
      canvas.classList.add("panning");
      const move = (e) => { canvas.scrollLeft -= e.movementX; canvas.scrollTop -= e.movementY; };
      canvas.addEventListener("pointermove", move);
      canvas.addEventListener("lostpointercapture", () => {
        canvas.classList.remove("panning");
        canvas.removeEventListener("pointermove", move);
      }, { once: true });
    });
  }
  setUp(document.querySelector("[data-canvas]"), (hwStore.get(`${where}:at`) ?? "0,0").split(",").map(Number));

  document.addEventListener("keydown", (event) => {
    const from = event.target.closest?.(".flow-svg a");
    if (!from || !event.key.startsWith("Arrow")) return;
    const links = [...from.closest("svg").querySelectorAll("a")];
    const { k, up } = from.dataset;
    let to;
    if (event.key === "ArrowRight") to = links.find((a) => a.dataset.up === k);
    else if (event.key === "ArrowLeft") to = links.find((a) => a.dataset.k === up);
    else {
      const beside = links.filter((a) => a.dataset.up === up);
      to = beside[beside.indexOf(from) + (event.key === "ArrowDown" ? 1 : -1)];
    }
    event.preventDefault();
    to?.focus();
  });
})();

// In <head> for the first paint.
if (!document.documentElement.dataset.theme) {
  const dark = matchMedia("(prefers-color-scheme: dark)");
  const follow = () => { document.documentElement.dataset.theme = dark.matches ? "dark" : "light"; };
  follow();
  dark.addEventListener("change", follow);
}

window.hwStore = {
  get(key) { try { return sessionStorage.getItem(key); } catch { return null; } },
  set(key, value) { try { sessionStorage.setItem(key, value); } catch {} },
  drop(key) { try { sessionStorage.removeItem(key); } catch {} },
};

// Kept words are one person's; `var` reruns.
var who = document.documentElement.dataset.who;
if (who && hwStore.get("hw-who") !== who) {
  try { sessionStorage.clear(); } catch {}
  hwStore.set("hw-who", who);
}

(() => {
  const open = () => document.querySelectorAll("details.profile[open], details.actions-menu[open], details.phone-menu[open]");
  document.addEventListener("click", (event) => {
    for (const menu of open()) if (!menu.contains(event.target)) menu.open = false;
  });
  document.addEventListener("keydown", (event) => {
    if (event.key !== "Escape") return;
    for (const menu of open()) {
      // Not the panel behind too.
      event.stopImmediatePropagation();
      if (menu.contains(document.activeElement)) menu.querySelector("summary").focus();
      menu.open = false;
    }
  });
})();

(() => {
  const sheet = document.querySelector(".deal-sheet, .panel");
  const place = (href) => {
    const url = new URL(href, location.href);
    for (const name of ["saved", "added", "do", "mail", "told"]) url.searchParams.delete(name);
    return url.pathname + url.search;
  };
  const from = hwStore.get("hw-back");
  hwStore.drop("hw-back");
  // Reload must not say "Saved."
  if (location.search.includes("saved=")) history.replaceState(null, "", place(location.href) + location.hash);
  // A refused save: straight to the box to fix.
  document.querySelector("[aria-invalid=true]")?.focus();
  if (sheet && !sheet.querySelector(":focus")) (sheet.querySelector(".condition-row.scroll-here select") ?? sheet).focus();
  // After styles; moving in a panel renames its link.
  if (!sheet && from) addEventListener("load", () => {
    const link = (to) => [...document.querySelectorAll("a[href]")].find((a) => a.checkVisibility() && place(a.getAttribute("href")) === to);
    (link(from) || link(hwStore.get("hw-open")))?.focus();
  });
  document.addEventListener("click", (event) => {
    const link = event.target.closest?.("a[href]");
    if (link && !sheet?.contains(link)) hwStore.set("hw-open", place(link.getAttribute("href")));
    if (sheet && event.target.closest?.("[data-close]")) hwStore.set("hw-back", place(location.href));
  });
  const changed = (box) => !box.form?.matches("[data-autosave]") && (box.options
    ? box.selectedIndex !== Math.max(0, [...box.options].findIndex((o) => o.defaultSelected))
    : "defaultValue" in box && (/ck|di/.test(box.type) ? box.checked !== box.defaultChecked : box.value !== box.defaultValue));
  document.addEventListener("keydown", (event) => {
    const close = document.querySelector("[data-close]");
    // "held": a refused save, closable once no typed words are left.
    const lost = close?.dataset.close ? (box) => box.closest("[data-saved]") ? changed(box) : box.value && !/^(hidden|checkbox|radio|select|date)/.test(box.type) : changed;
    if (event.key === "Escape" && !event.isComposing && ![...(sheet?.querySelectorAll("input, select, textarea") || [event.target])].some(lost)) close?.click();
    // Panel covers only a narrow screen.
    if (event.key !== "Tab" || !sheet || getComputedStyle(sheet).position !== "fixed") return;
    const all = [...sheet.querySelectorAll("a[href], button, input, select, textarea, summary")]
      .filter((el) => el.type !== "hidden" && !el.disabled && el.checkVisibility());
    const at = all.indexOf(document.activeElement);
    if (event.shiftKey ? at > 0 : at >= 0 && at < all.length - 1) return;
    event.preventDefault();
    all.at(event.shiftKey ? -1 : 0)?.focus();
  });
})();

(() => {
  const board = document.querySelector("[data-board]");
  if (!board) return;
  let dragged = null;
  const clean = () => {
    board.querySelectorAll(".dragging").forEach((el) => el.classList.remove("dragging"));
    board.querySelectorAll(".drop-target").forEach((el) => el.classList.remove("drop-target"));
  };
  board.addEventListener("dragstart", (event) => {
    const card = event.target.closest(".deal-card[data-deal-id]");
    if (!card || card.getAttribute("draggable") !== "true") return;
    dragged = card;
    card.classList.add("dragging");
    event.dataTransfer.effectAllowed = "move";
    event.dataTransfer.setData("text/plain", card.dataset.dealId);
  });
  board.addEventListener("dragend", () => {
    dragged = null;
    clean();
  });
  board.addEventListener("dragover", (event) => {
    if (!dragged) return;
    const cards = event.target.closest(".stage-cards");
    if (!cards) return;
    event.preventDefault();
    event.dataTransfer.dropEffect = "move";
    board.querySelectorAll(".drop-target").forEach((el) => el.classList.remove("drop-target"));
    cards.closest(".stage-col").classList.add("drop-target");
  });
  board.addEventListener("drop", (event) => {
    if (!dragged) return;
    const cards = event.target.closest(".stage-cards");
    if (!cards) return;
    event.preventDefault();
    const column = cards.closest(".stage-col[data-stage]");
    if (!column) return;
    // Sorted another way, the place dropped at says nothing about the board's order.
    const sorted = board.dataset.sorted !== undefined;
    if (sorted && column.contains(dragged)) return clean();
    const form = document.createElement("form");
    form.method = "post";
    form.action = `/pipeline/deals/${dragged.dataset.dealId}/move${board.dataset.board ?? ""}`;
    const input = (name, value) => {
      const el = document.createElement("input");
      el.type = "hidden";
      el.name = name;
      el.value = value;
      form.append(el);
    };
    let before = "";
    const visible = [...cards.querySelectorAll(".deal-card[data-deal-id]")].filter((card) => card !== dragged);
    for (const card of visible) {
      const box = card.getBoundingClientRect();
      if (event.clientY < box.top + box.height / 2) {
        before = card.dataset.dealId;
        break;
      }
    }
    // A paged column drops after its last loaded card, not at the end of the stage.
    const after = !before && cards.querySelector(".stage-more") && visible.length
      ? visible[visible.length - 1].dataset.dealId
      : "";
    input("stage_id", column.dataset.stage);
    input("before", sorted ? "" : before);
    input("after", sorted ? "" : after);
    clean();
    document.body.append(form);
    form.submit();
  });
})();

// Typed values survive a POST nobody answered.
(() => {
  const key = `hw-save:${location.pathname}${location.search}`;
  const actionOf = (form) => form.getAttribute("action") || "";
  const pageOf = (action) => {
    try { return new URL(action, location.href).pathname; } catch { return ""; }
  };
  const visibleField = (el) => {
    if (!(el instanceof HTMLInputElement || el instanceof HTMLTextAreaElement || el instanceof HTMLSelectElement)) return false;
    return !["hidden", "submit", "button", "file", "password"].includes(el.type);
  };
  const visibleNames = (form) => {
    const names = [];
    for (const el of form.querySelectorAll("[name]")) {
      if (visibleField(el) && !names.includes(el.name)) names.push(el.name);
    }
    return names.sort();
  };
  const sameVisibleFields = (form, names) => {
    const have = visibleNames(form);
    return have.length === names.length && have.every((name, i) => name === names[i]);
  };
  // `data-keep` fields travel too.
  const drafted = (el) => visibleField(el) || el.dataset?.keep !== undefined;
  const visibleValues = (form) => {
    const values = {};
    for (const el of form.querySelectorAll("[name]")) {
      if (!drafted(el)) continue;
      if ((el.type === "checkbox" || el.type === "radio") && !el.checked) continue;
      if (el.type === "checkbox") (values[el.name] ||= []).push(el.value);
      else values[el.name] = el.value;
    }
    return values;
  };
  const draftOf = (form) => ({
    action: actionOf(form),
    formIndex: [...document.forms].indexOf(form),
    fields: visibleNames(form),
    values: visibleValues(form),
  });
  const keep = (draft) => hwStore.set(key, JSON.stringify(draft));
  const drop = () => hwStore.drop(key);
  window.hwDraft = { keep: (form, signedOut) => keep({ ...draftOf(form), signedOut }), drop };
  const saved = hwStore.get(key);
  if (saved) {
    try {
      const draft = JSON.parse(saved);
      const forms = [...document.forms];
      const wanted = Array.isArray(draft.fields)
        ? draft.fields.filter((name) => typeof name === "string")
        : Object.keys(draft.values || {}).sort();
      const fits = (candidate) => pageOf(actionOf(candidate)) === pageOf(draft.action)
        && sameVisibleFields(candidate, wanted);
      const indexed = forms[draft.formIndex];
      const form = indexed && fits(indexed) ? indexed : forms.find(fits);
      if (!form) {
        drop();
      } else {
        const notice = document.createElement("div");
        notice.className = "notice notice-danger";
        notice.setAttribute("role", "alert");
        notice.textContent = draft.signedOut
          ? "Signed out. Your change wasn't saved."
          : "Couldn't reach the server, so your change may not have saved.";
        form.before(notice);
        form.closest("details")?.setAttribute("open", "");
        // Shows the editor's Save.
        form.classList.add("unsaved");
        for (const [name, value] of Object.entries(draft.values || {})) {
          const field = form.elements[name];
          if (!field) continue;
          if (field instanceof RadioNodeList) {
            for (const item of field) if (item.value === value && visibleField(item)) item.checked = true;
          } else {
            if (!visibleField(field) && field.dataset?.keep === undefined) continue;
            if (field.type !== "checkbox") field.value = value;
          }
        }
        // An unticked box stays unticked.
        for (const box of form.querySelectorAll('input[type="checkbox"][name]')) {
          box.checked = !!draft.values?.[box.name]?.includes(box.value);
        }
        // Once: an old key brought back later would stop a deliberate resend.
        drop();
      }
    } catch {
      drop();
    }
  }
  // The first answer may show a value only once.
  const flights = new WeakMap();
  // The server gives up at 30 s.
  const GIVE_UP_MS = 45_000;
  // Shows a send is out; returns the undo.
  const pending = (form, pressed) => {
    const marked = [...form.elements]
      .filter((el) => el.type === "submit" && el.getAttribute("formmethod") !== "get")
      .map((el) => [el, el === pressed ? "aria-busy" : "aria-disabled"]);
    marked.forEach(([el, mark]) => el.setAttribute(mark, "true"));
    return () => marked.forEach(([el, mark]) => el.removeAttribute(mark));
  };
  document.addEventListener("submit", async (event) => {
    if (event.submitter?.getAttribute("formmethod") === "get") return;
    const form = event.target;
    // A field named "method" hides form.method.
    if (!(form instanceof HTMLFormElement) || form.getAttribute("method")?.toLowerCase() !== "post") return;
    if (pageOf(actionOf(form)) === "/theme" || form.dataset.native !== undefined || form.enctype === "multipart/form-data") return;
    event.preventDefault();
    let flight = flights.get(form);
    if (flight?.out) return;
    // A retry shares the flight: one answer is shown.
    if (!flight || flight.shown) flights.set(form, flight = { tries: 0, shown: false });
    const turn = ++flight.tries;
    const settle = pending(form, event.submitter);
    const idle = () => {
      if (turn !== flight.tries || !flight.out) return;
      flight.out = false;
      settle();
    };
    flight.out = true;
    const giveUp = setTimeout(idle, GIVE_UP_MS);
    const draft = draftOf(form);
    keep(draft);
    const signedOut = () => keep({ ...draft, signedOut: true });
    try {
      const body = new URLSearchParams();
      new FormData(form).forEach((value, key) => {
        if (typeof value === "string") body.append(key, value);
      });
      if (event.submitter?.name) body.append(event.submitter.name, event.submitter.value);
      // A button's formaction wins.
      const response = await fetch(event.submitter?.getAttribute("formaction") || actionOf(form), {
        method: "POST",
        body,
        credentials: "same-origin",
      });
      // Signed out answers 401 or redirects away; HighWest marks its own answers.
      const ours = response.status !== 401 && response.headers.get("x-highwest");
      // Body first: a half answer keeps the draft.
      const html = ours && !response.redirected ? await response.text() : "";
      if (ours) drop();
      // A late lost try counts only if it worked.
      if (flight.shown || (turn !== flight.tries && !(ours && response.ok))) return;
      if (!ours) {
        // 5xx, size and rate refusals aren't sign-outs.
        if (response.status < 500 && response.status !== 413 && response.status !== 429) signedOut();
        location.reload();
        return;
      }
      flight.shown = true;
      if (response.redirected) {
        // fetch drops the #fragment.
        const to = response.url + (form.dataset.land || "");
        // A written answer holds this history entry; Back skips it.
        if (window.hwWritten) location.replace(to);
        else location.href = to;
        return;
      }
      window.hwWritten = true;
      document.open();
      document.write(html);
      document.close();
    } catch {
      // Unknown outcome: never resend.
      const gone = await fetch(location.href, { redirect: "manual", cache: "no-store", signal: AbortSignal.timeout(5000) })
        .then((r) => r.type === "opaqueredirect" || r.status === 401, () => false);
      if (flight.shown || turn !== flight.tries) return;
      if (gone) signedOut();
      location.reload();
    } finally {
      clearTimeout(giveUp);
      idle();
    }
  });
})();

(() => {
  const apply = (row) => {
    const operations = JSON.parse(row.dataset.ops);
    const field = row.querySelector("[data-condition-field-select]");
    const op = row.querySelector("[data-condition-op]");
    if (!field || !op || !operations[field.value]) return;
    const old = op.value;
    op.replaceChildren(...operations[field.value].map(([value, label]) => {
      const option = document.createElement("option");
      option.value = value;
      option.textContent = label;
      return option;
    }));
    op.value = operations[field.value].some(([value]) => value === old) ? old : operations[field.value][0][0];
    const text = row.querySelector("[data-condition-text]");
    const stage = row.querySelector("[data-condition-stage]");
    if (text) text.hidden = !["tag", "owner", "reply"].includes(field.value);
    if (stage) stage.hidden = field.value !== "deal_stage";
  };
  document.addEventListener("change", (event) => {
    const row = event.target.matches("[data-condition-field-select]") && event.target.closest("[data-condition-field]");
    if (row) apply(row);
  });
})();

document.addEventListener("change", (event) => {
  const row = event.target.matches("[data-wait-kind]") && event.target.closest("[data-wait-row]");
  if (!row) return;
  const waitingFor = row.querySelector("[data-wait-for]");
  const waitingUntil = row.querySelector("[data-wait-until]");
  if (waitingFor) waitingFor.hidden = event.target.value === "until";
  if (waitingUntil) waitingUntil.hidden = event.target.value !== "until";
});

document.querySelectorAll("[data-tick-all]").forEach((all) => {
  all.hidden = false;
  all.addEventListener("change", () => all.closest("table").querySelectorAll('input[name="id"]').forEach((box) => (box.checked = all.checked)));
});

document.querySelectorAll("[data-copy]").forEach((button) => {
  const target = document.getElementById(button.dataset.copy);
  if (!target || !navigator.clipboard) return;
  button.hidden = false;
  button.addEventListener("click", () => {
    navigator.clipboard.writeText(target.value).then(() => { button.textContent = "Copied"; });
  });
});

// A shown text count skips the confirm page.
(() => {
  const plain = "@£$¥èéùìòÇ\nØø\rÅåΔ_ΦΓΛΩΠΨΣΘΞÆæßÉ !\"#¤%&'()*+,-./0123456789:;<=>?¡ABCDEFGHIJKLMNOPQRSTUVWXYZÄÖÑÜ§¿abcdefghijklmnopqrstuvwxyzäöñüà";
  const extra = "^{}\\[~]|€\f";
  const words = (text, max) => {
    const chars = [...text];
    if (max) return `${chars.length.toLocaleString("en")} of ${max} characters.`;
    if (!chars.length) return "";
    const isPlain = chars.every((c) => plain.includes(c) || extra.includes(c));
    const units = isPlain ? chars.reduce((n, c) => n + (extra.includes(c) ? 2 : 1), 0) : text.length;
    const [one, each] = isPlain ? [160, 153] : [70, 67];
    const texts = units <= one ? 1 : Math.ceil(units / each);
    return `${chars.length} ${chars.length === 1 ? "character" : "characters"}, ${texts} ${texts === 1 ? "text" : "texts"}`;
  };
  document.querySelectorAll("[data-text-count]").forEach((box) => {
    const out = document.getElementById(box.dataset.textCount);
    const seen = box.form?.querySelector("[data-text-seen]");
    if (!out) return;
    const show = () => { out.textContent = words(box.value, box.dataset.max); if (seen) seen.value = "1"; };
    box.addEventListener("input", show);
    show();
  });
})();

document.addEventListener("keydown", (event) => {
  const target = event.target;
  if (event.key !== "Enter" || !(target instanceof HTMLInputElement) || !target.dataset.find) return;
  event.preventDefault();
  document.getElementById(target.dataset.find)?.click();
});

// Only an unchosen zone is filled.
(() => {
  const zone = Intl.DateTimeFormat().resolvedOptions().timeZone;
  if (!zone || !zone.includes("/")) return;
  const box = document.querySelector("select[data-zone-preset]");
  if (box && !box.value) {
    // The list may spell the zone differently.
    if (![...box.options].some((option) => option.value === zone)) box.add(new Option(zone, zone), 1);
    box.value = zone;
  }
  if (!document.querySelector("[data-first-zone]")) return;
  fetch("/settings/time-zone", { method: "POST", body: new URLSearchParams({ time_zone: zone }), credentials: "same-origin" })
    .then((response) => { if (response.status === 204) location.reload(); })
    .catch(() => {});
})();

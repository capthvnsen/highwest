// The page scripts, run against a stand-in for the page: only what they touch is here.
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import vm from "node:vm";

const read = (name) => readFileSync(new URL(`../../assets/${name}`, import.meta.url), "utf8");

class Node {
  constructor(props = {}) {
    this.dataset = {};
    this.attributes = {};
    this.found = {};
    this.classes = new Set();
    this.classList = {
      add: (c) => this.classes.add(c),
      remove: (c) => this.classes.delete(c),
      toggle: (c, on) => (on ? this.classes.add(c) : this.classes.delete(c)),
      contains: (c) => this.classes.has(c),
    };
    Object.assign(this, props);
  }
  querySelector(selector) { return [this.found[selector]].flat()[0] ?? null; }
  querySelectorAll(selector) { return [this.found[selector] ?? []].flat(); }
  getAttribute(name) { return this.attributes[name] ?? null; }
  setAttribute(name, value) { this.attributes[name] = value; }
  removeAttribute(name) { delete this.attributes[name]; }
  contains(other) { return other === this || Object.values(this.found).flat().includes(other); }
  closest() { return null; }
  matches(selector) { return !!this.is?.includes(selector); }
  focus() { this.focused = true; }
  addEventListener() {}
  click() { this.clicks = (this.clicks ?? 0) + 1; }
  before(node) { (this.said ??= []).push(node); }
  remove() {}
}
class HTMLInputElement extends Node {}
class HTMLTextAreaElement extends Node {}
class HTMLSelectElement extends Node {}
class HTMLFormElement extends Node {}
class RadioNodeList {}

const input = (name, value = "", more = {}) =>
  new HTMLInputElement({ name, value, defaultValue: value, type: "text", checked: false, defaultChecked: false, ...more });

const formOf = (action, fields, more = {}) => {
  const form = new HTMLFormElement({ method: "post", enctype: "", attributes: { action, method: "post" }, is: ["[data-autosave]"], ...more });
  fields.forEach((field) => { field.form = form; });
  form.found["[name]"] = fields;
  form.elements = Object.assign([...fields], Object.fromEntries(fields.map((f) => [f.name, f])));
  return form;
};

// One load of a page. `tab` is the browser tab: what it stored outlives the load.
const load = ({ tab = new Map(), who = "ada@example.com", forms = [], found = {}, answer, scripts = ["hw.js"], theme = "light", device, ids = {} } = {}) => {
  const listeners = {};
  // A capturing listener hears it first, as in a page.
  const on = (type, run, capture) => (listeners[type] ??= [])[capture === true ? "unshift" : "push"](run);
  const seen = { reloads: 0, sent: [], timers: [] };
  const document = new Node({
    forms,
    found,
    activeElement: null,
    documentElement: new Node({ dataset: { theme, who } }),
    addEventListener: on,
    createElement: () => new Node(),
    getElementById: () => new Node(),
  });
  document.getElementById = (id) => ids[id] ?? new Node();
  const page = {
    document,
    addEventListener: on,
    sessionStorage: {
      getItem: (k) => tab.get(k) ?? null,
      setItem: (k, v) => tab.set(k, String(v)),
      removeItem: (k) => tab.delete(k),
      clear: () => tab.clear(),
    },
    location: { href: "http://x/contacts/1", pathname: "/contacts/1", search: "", hash: "", reload: () => { seen.reloads += 1; } },
    history: { replaceState() {} },
    navigator: { clipboard: {} },
    URL, URLSearchParams, Intl, Promise, WeakMap, Set, Map, JSON, Object, Array, String, Number, Math,
    HTMLInputElement, HTMLTextAreaElement, HTMLSelectElement, HTMLFormElement, RadioNodeList,
    getComputedStyle: () => ({ position: "static" }),
    matchMedia: () => device ?? { matches: false, addEventListener() {} },
    AbortSignal: { timeout: (ms) => ({ ms }) },
    FormData: class {
      constructor(form) { this.pairs = form.found["[name]"].map((f) => [f.name, f.value]); }
      forEach(run) { this.pairs.forEach(([k, v]) => run(v, k)); }
      [Symbol.iterator]() { return this.pairs[Symbol.iterator](); }
    },
    fetch: async (url, options = {}) => { seen.sent.push({ url, options }); return answer(url, options); },
    setTimeout: (run, ms) => { seen.timers.push({ run, ms }); return seen.timers.length; },
    clearTimeout: (id) => { if (seen.timers[id - 1]) seen.timers[id - 1].run = () => {}; },
  };
  page.window = page;
  vm.createContext(page);
  for (const name of scripts) vm.runInContext(read(name), page, { filename: name });
  const fire = async (type, event) => {
    let stopped = false;
    const full = { preventDefault() { this.prevented = true; }, stopImmediatePropagation() { stopped = true; }, ...event };
    for (const run of listeners[type] ?? []) {
      await run(full);
      if (stopped) break;
    }
    return full;
  };
  // What document.write does after a refused or direct answer: the scripts run again here.
  const again = () => { for (const name of scripts) vm.runInContext(read(name), page, { filename: name }); };
  return { tab, document, seen, fire, again, page };
};

const ours = (status, more = {}) => async () => ({
  status, ok: status < 300, redirected: false,
  headers: { get: (name) => (name === "x-highwest" ? "1" : null) },
  text: async () => "", ...more,
});
const theirs = (status) => ours(status, { headers: { get: () => null } });
const lost = async () => { throw new TypeError("offline"); };

const noteForm = (body = "") => formOf("/contacts/1/notes", [input("body", body)]);

// Types a note, sends it into `answer`, and loads the page again in the same tab.
const sendThenReload = async (answer, again = {}) => {
  const form = noteForm();
  const first = load({ forms: [form], answer });
  form.elements.body.value = "Call back Friday";
  await first.fire("submit", { target: form });
  const after = noteForm();
  load({ tab: first.tab, forms: [after], answer, ...again });
  return { first, after, said: after.said?.[0]?.textContent };
};

test("a send nobody answered brings the words back and says the server wasn't reached", async () => {
  const { first, after, said } = await sendThenReload(async (url, options) => {
    if (options.method === "POST") throw new TypeError("offline");
    return lost();
  });
  assert.equal(first.seen.reloads, 1);
  assert.equal(after.elements.body.value, "Call back Friday");
  assert.equal(said, "Couldn't reach the server, so your change may not have saved.");
});

test("a form brought back inside a closed box opens the box and shows its Save", async () => {
  const box = new Node();
  const form = noteForm();
  const first = load({ forms: [form], answer: lost });
  form.elements.body.value = "Call back Friday";
  await first.fire("submit", { target: form });
  const after = noteForm();
  after.closest = () => box;
  load({ tab: first.tab, forms: [after], answer: lost });
  assert.equal(box.attributes.open, "");
  assert.ok(after.classes.has("unsaved"));
});

test("with no theme chosen the page follows the device", () => {
  let changed;
  const device = { matches: true, addEventListener: (_, run) => { changed = run; } };
  const page = load({ theme: "", device });
  assert.equal(page.document.documentElement.dataset.theme, "dark");
  device.matches = false;
  changed();
  assert.equal(page.document.documentElement.dataset.theme, "light");
});

test("signed out is said only when it is that", async () => {
  for (const [status, said] of [
    [401, "Signed out. Your change wasn't saved."],
    [200, "Signed out. Your change wasn't saved."],
    [413, "Couldn't reach the server, so your change may not have saved."],
    [429, "Couldn't reach the server, so your change may not have saved."],
    [502, "Couldn't reach the server, so your change may not have saved."],
  ]) {
    const got = await sendThenReload(theirs(status));
    assert.equal(got.said, said, `${status}`);
    assert.equal(got.after.elements.body.value, "Call back Friday", `${status}`);
  }
});

test("words kept for one person are dropped when another signs in on the tab", async () => {
  const same = await sendThenReload(theirs(401));
  assert.equal(same.after.elements.body.value, "Call back Friday");
  const other = await sendThenReload(theirs(401), { who: "bo@example.com" });
  assert.equal(other.after.elements.body.value, "");
  assert.equal(other.said, undefined);
  assert.ok(![...other.first.tab.values()].some((v) => v.includes("Call back")));
});

test("escape closes a menu first, then a panel with nothing to lose", async () => {
  const summary = new Node();
  const menu = new Node({ open: true, found: { summary } });
  const close = new Node({ dataset: { close: "" } });
  const box = input("title", "");
  const sheet = new Node({ found: { "input, select, textarea": [box] } });
  const open = "details.profile[open], details.actions-menu[open], details.phone-menu[open]";
  const page = load({ found: { ".deal-sheet, .panel": sheet, "[data-close]": close, [open]: [menu] } });
  page.document.activeElement = summary;
  menu.contains = (el) => el === summary;
  await page.fire("keydown", { key: "Escape", target: summary });
  assert.equal(menu.open, false);
  assert.ok(summary.focused);
  assert.equal(close.clicks, undefined, "the panel behind stays");
  delete page.document.found[open];
  const escape = async () => { await page.fire("keydown", { key: "Escape", target: box }); return close.clicks ?? 0; };
  box.value = "typed";
  assert.equal(await escape(), 0, "typed words are not lost");
  box.value = "";
  assert.equal(await escape(), 1);
  const tick = input("urgent", "true", { type: "checkbox", checked: true });
  sheet.found["input, select, textarea"] = [tick];
  assert.equal(await escape(), 1, "a ticked box is not lost either");
});

test("a refused save drawn again closes on escape only once the typing is cleared", async () => {
  const close = new Node({ dataset: { close: "held" } });
  // Drawn back by the server, so what was typed is each box's default.
  const box = input("title", "Typed before the refusal");
  const hidden = input("key", "abc", { type: "hidden" });
  // Drawn with a day in it, by nobody's typing.
  const day = input("date", "2026-12-01", { type: "date" });
  const pick = input("owner", "ada", { type: "select-one" });
  const sheet = new Node({ found: { "input, select, textarea": [box, hidden, day, pick] } });
  const page = load({ found: { ".deal-sheet, .panel": sheet, "[data-close]": close } });
  await page.fire("keydown", { key: "Escape", target: box });
  assert.equal(close.clicks, undefined);
  box.value = "";
  await page.fire("keydown", { key: "Escape", target: box });
  assert.equal(close.clicks, 1);
  // A deal's own saved fields are not typed words.
  const title = input("title", "Roof");
  title.closest = (of) => of === "[data-saved]";
  sheet.found["input, select, textarea"] = [title, box];
  await page.fire("keydown", { key: "Escape", target: box });
  assert.equal(close.clicks, 2);
  title.value = "Roof and gutters";
  await page.fire("keydown", { key: "Escape", target: box });
  assert.equal(close.clicks, 2);
});

test("a refused save puts the cursor in the box to fix", () => {
  const box = input("email", "not-an-email");
  load({ found: { "[aria-invalid=true]": box } });
  assert.ok(box.focused);
});

test("a panel opens with the cursor in it, on a condition just added", () => {
  const field = new Node();
  for (const added of [null, field]) {
    const sheet = new Node({ found: added ? { ".condition-row.scroll-here select": added } : {} });
    load({ found: { ".deal-sheet, .panel": sheet } });
    assert.ok((added ?? sheet).focused);
    assert.ok(!added || !sheet.focused);
  }
});

test("a click outside closes an open menu", async () => {
  const menu = new Node({ open: true });
  const page = load({ found: { "details.profile[open], details.actions-menu[open], details.phone-menu[open]": [menu] } });
  await page.fire("click", { target: new Node() });
  assert.equal(menu.open, false);
});

// The workflow editor, with one autosaved form that has just been typed in.
const editor = async (answer) => {
  const status = new Node();
  const form = formOf("/workflows/1/settings", [input("reentry", "true")]);
  form.found["[data-save-status]"] = status;
  const flow = new Node();
  const page = load({ forms: [form], found: { ".flow-page": flow }, answer, scripts: ["hw.js", "canvas.js"] });
  await page.fire("input", { type: "input", target: form.elements.reentry });
  const leaving = async () => !!(await page.fire("beforeunload", {})).prevented;
  const save = async () => {
    page.seen.timers.find((t) => t.ms === 700).run();
    for (let i = 0; i < 20; i += 1) await new Promise((done) => setImmediate(done));
  };
  return { page, status, form, leaving, save };
};

test("the editor asks before leaving until typing is saved", async () => {
  const { page, status, leaving, save } = await editor(ours(204));
  assert.ok(await leaving());
  await save();
  assert.equal(page.seen.sent[0].options.headers["x-hw-auto"], "1");
  assert.equal(status.textContent, "Saved");
  assert.ok(!(await leaving()));
});

test("an autosave unanswered for 15 seconds is given up, said, and still asked about", async () => {
  const { page, status, form, leaving, save } = await editor(async () => {
    throw Object.assign(new Error("late"), { name: "TimeoutError" });
  });
  await save();
  assert.equal(page.seen.sent[0].options.signal.ms, 15_000);
  assert.equal(status.textContent, "Couldn't reach the server, so your change may not have saved.");
  assert.ok(form.classes.has("unsaved"));
  assert.ok(await leaving());
});

test("an autosave turned away for size or rate is not called signed out", async () => {
  for (const [code, reloads] of [[413, 0], [429, 0], [502, 0], [401, 1]]) {
    const { page, status, save } = await editor(theirs(code));
    await save();
    assert.equal(page.seen.reloads, reloads, `${code}`);
    if (!reloads) assert.equal(status.textContent, "Couldn't reach the server, so your change may not have saved.");
  }
});

// A refused form comes back written into the same window, so every script on it runs again.
test("the script runs a second time in the same window", async () => {
  const menu = new Node({ open: true });
  const page = load({ scripts: ["hw.js", "hw.js"], found: { "details.profile[open], details.actions-menu[open], details.phone-menu[open]": [menu] } });
  await page.fire("click", { target: new Node() });
  assert.equal(menu.open, false);
});

// A checkbox written with no value reads "on" and defaults to "": only its tick can change.
test("escape closes a panel whose only box is an untouched tick with no value", async () => {
  const close = new Node({ dataset: { close: "" } });
  const tick = input("email_customer", "on", { type: "checkbox", defaultValue: "", checked: true, defaultChecked: true });
  const sheet = new Node({ found: { "input, select, textarea": [tick] } });
  const page = load({ found: { ".deal-sheet, .panel": sheet, "[data-close]": close } });
  await page.fire("keydown", { key: "Escape", target: tick });
  assert.equal(close.clicks, 1);
  tick.checked = false;
  await page.fire("keydown", { key: "Escape", target: tick });
  assert.equal(close.clicks, 1, "a cleared tick is a change");
});

test("an empty text box counts nothing until something is typed", async () => {
  const out = new Node();
  const box = new HTMLTextAreaElement({ value: "", dataset: { textCount: "count" } });
  box.addEventListener = (_, show) => { box.typed = show; };
  load({ found: { "[data-text-count]": [box] }, ids: { count: out } });
  assert.equal(out.textContent, "");
  box.value = "Hi";
  box.typed();
  assert.equal(out.textContent, "2 characters, 1 text");
});

test("a box with a limit counts against it as it is typed in", () => {
  const out = new Node();
  const box = new HTMLTextAreaElement({ value: "", dataset: { textCount: "count", max: "4,000" } });
  box.addEventListener = (_, show) => { box.typed = show; };
  load({ found: { "[data-text-count]": [box] }, ids: { count: out } });
  box.value = "x".repeat(6000);
  box.typed();
  assert.equal(out.textContent, "6,000 of 4,000 characters.");
});

test("a page written over itself runs the script again, and Copy still appears", () => {
  const copy = new Node({ dataset: { copy: "key" }, hidden: true });
  const page = load({ found: { "[data-copy]": [copy] }, ids: { key: new Node() } });
  copy.hidden = true;
  page.again();
  assert.equal(copy.hidden, false);
});

test("a form with a field named method is still sent by the script, once", async () => {
  const method = input("method", "POST");
  const form = formOf("/workflows/1/step", [method], { method, is: [] });
  const page = load({ forms: [form], answer: ours(200, { redirected: true, url: "http://x/workflows/1" }) });
  const event = await page.fire("submit", { target: form });
  assert.ok(event.prevented);
  assert.equal(page.seen.sent.length, 1);
});

// A panel's autosaved form beside the boxes the editor treats differently.
const panel = async (answer, fields, more = {}) => {
  const form = formOf("/workflows/1/step", fields, more);
  form.found["[type=password]"] = fields.filter((f) => f.type === "password");
  form.requestSubmit = () => { form.submitted = (form.submitted ?? 0) + 1; };
  const page = load({ forms: [form], found: { ".flow-page": new Node() }, answer, scripts: ["hw.js", "canvas.js"] });
  const settle = async () => { for (let i = 0; i < 20; i += 1) await new Promise((done) => setImmediate(done)); };
  const type = (target, kind = "input") => page.fire(kind, { type: kind, target });
  const wait = async () => { page.seen.timers.filter((t) => t.ms === 700).at(-1)?.run(); await settle(); };
  const leaving = async () => !!(await page.fire("beforeunload", {})).prevented;
  return { page, form, type, wait, settle, leaving };
};

test("a sealed value or an address is not saved half typed, and is not lost either", async () => {
  const secret = input("header.0.value", "", { type: "password", is: ["[data-late]"] });
  const { page, type, wait, settle, leaving } = await panel(ours(204), [secret]);
  secret.value = "Bearer ab";
  await type(secret);
  await wait();
  assert.equal(page.seen.sent.length, 0);
  assert.ok(await leaving());
  await type(secret, "change");
  await wait();
  await settle();
  assert.equal(page.seen.sent.filter((s) => s.options.method === "POST").length, 1);
  // Saved, the box empties, so a changed address can't seal the old words again.
  assert.equal(secret.value, "");
  assert.equal(secret.placeholder, "Saved");
  assert.ok(!(await leaving()));
});

test("a button that redraws the page waits for a save that was refused", async () => {
  let status = 422;
  const url = input("url", "");
  const { page, form, type, wait, settle } = await panel((...a) => ours(status)(...a), [url]);
  url.value = "nonsense";
  await type(url);
  await wait();
  const press = () => page.fire("submit", { target: form, submitter: { dataset: { first: "" } } });
  assert.ok((await press()).prevented);
  await settle();
  assert.equal(form.submitted, undefined);
  status = 204;
  assert.ok((await press()).prevented);
  await settle();
  assert.equal(form.submitted, 1);
});

test("a pasted example is asked about until it is sent or cleared", async () => {
  const example = input("example", "");
  const { type, leaving } = await panel(ours(204), [example], { dataset: { guard: "" }, is: [] });
  example.value = "{}";
  await type(example);
  assert.ok(await leaving());
  example.value = "";
  await type(example);
  assert.ok(!(await leaving()));
});

test("a switched kind is reloaded as one nobody has filled in yet", async () => {
  const kind = input("waitKind", "until", { is: ["[data-reload]"], dataset: { reload: "blank" } });
  const { page, type, wait } = await panel(ours(204), [kind]);
  let at = "";
  page.page.history.replaceState = (state, title, url) => { at = String(url); };
  await type(kind, "change");
  await wait();
  assert.equal(page.seen.reloads, 1);
  assert.match(at, /[?&]added=2/);
});

// `visit.js` on the business's own page: what it sends and keeps.
const site = ({ nav = {}, kept = new Map(), storage, fetch } = {}) => {
  const sent = [];
  const listeners = {};
  const page = {
    navigator: nav, URL, Uint8Array, Array, crypto,
    document: { currentScript: { src: "https://crm.example/visit.js" }, addEventListener: (type, run) => { listeners[type] = run; } },
    localStorage: storage ?? { getItem: (k) => kept.get(k) ?? null, setItem: (k, v) => kept.set(k, v) },
    fetch: fetch ?? (async (url, options) => { sent.push({ url, options }); }),
  };
  vm.runInNewContext(read("visit.js"), page);
  const submit = (action) => {
    const formData = new Map();
    listeners.formdata?.({ target: { getAttribute: () => action }, formData });
    return formData.get("hw_visit");
  };
  return { sent, kept, listeners, submit };
};

test("the visit script is silent until a HighWest form is sent, then says only its token", () => {
  const first = site();
  assert.equal(first.submit("https://other.example/f/abc"), undefined);
  assert.equal(first.submit(null), undefined);
  assert.equal(first.kept.size, 0);
  const token = first.submit("https://crm.example/f/abc");
  assert.match(token, /^[0-9a-f]{64}$/);
  assert.equal(first.submit("https://crm.example/f/abc"), token);
  assert.equal(first.sent.length, 0);
  const back = site({ kept: first.kept });
  assert.equal(back.sent.length, 1);
  assert.equal(back.sent[0].url, "https://crm.example/visit");
  const { body, credentials, mode, headers } = back.sent[0].options;
  assert.deepEqual([body, credentials, mode, headers], [token, "omit", "no-cors", undefined]);
});

test("the visit script does nothing under a privacy signal and never breaks the page", () => {
  for (const nav of [{ globalPrivacyControl: true }, { doNotTrack: "1" }]) {
    const quiet = site({ nav, kept: new Map([["hw_visit", "x"]]) });
    assert.equal(quiet.sent.length, 0);
    assert.deepEqual(quiet.listeners, {});
  }
  const blocked = { getItem() { throw new Error("denied"); }, setItem() { throw new Error("denied"); } };
  site({ storage: blocked });
  const full = site({ storage: { getItem: () => null, setItem() { throw new Error("full"); } } });
  assert.equal(full.submit("https://crm.example/f/abc"), undefined);
  site({ kept: new Map([["hw_visit", "x"]]), fetch: () => { throw new Error("blocked"); } });
});

test("a photo added to a reply is left to the browser to send, and the reply itself is not", async () => {
  const form = formOf("/conversations/1/reply", [input("body", "Hi")]);
  const page = load({ forms: [form], answer: ours(200), scripts: ["hw.js", "phone.js"] });
  const posts = () => page.seen.sent.filter(({ options }) => options.method === "POST").length;
  const send = await page.fire("submit", { target: form, submitter: new Node({ formEnctype: "" }) });
  assert.equal(send.prevented, true);
  assert.equal(posts(), 1);
  const add = await page.fire("submit", { target: form, submitter: new Node({ formEnctype: "multipart/form-data" }) });
  assert.equal(add.prevented, undefined);
  assert.equal(posts(), 1);
});

test("a tapped notification goes to its conversation, in the page that has it open when one does", async () => {
  const on = {};
  const shown = [];
  const opened = [];
  const open = { url: "https://crm.example/conversations/7?from=1", said: [], postMessage(m) { this.said.push(m); }, focus() { this.focused = true; } };
  const self = {
    location: { origin: "https://crm.example" },
    addEventListener: (type, heard) => { on[type] = heard; },
    registration: { showNotification: async (title, options) => { shown.push({ title, ...options }); } },
    clients: { matchAll: async () => [open], openWindow: async (url) => { opened.push(url); } },
  };
  const asked = [];
  const badge = [];
  self.navigator = { setAppBadge: async (n) => { badge.push(n); } };
  vm.runInNewContext(read("sw.js"), { self, URL, Promise, fetch: async (url) => { asked.push(url); } });
  const fire = async (type, event) => {
    let work;
    on[type]({ ...event, waitUntil: (w) => { work = w; } });
    await work;
  };
  await fire("push", { data: { json: () => ({ title: "Ada", body: "New text", tag: "/conversations/7", url: "/conversations/7", waiting: 2 }) } });
  // Phones end a page's notifications when one push shows none.
  await fire("push", { data: null });
  assert.deepEqual(shown.map((n) => [n.title, n.data]), [["Ada", "/conversations/7"], ["HighWest", "/today"]]);
  assert.deepEqual([badge, asked], [[2], ["/phone/state", "/phone/state"]]);
  const tap = (data) => fire("notificationclick", { notification: { data, close() {} } });
  await tap("/conversations/7");
  assert.deepEqual([open.said, open.focused, opened], [["news"], true, []]);
  await tap("/conversations/8");
  assert.deepEqual(opened, ["https://crm.example/conversations/8"]);
});

// The worker, with what its page asked the network for. `gone` is no connection.
const workerOf = ({ gone = false, subscribe } = {}) => {
  const on = {};
  const sent = [];
  const self = {
    addEventListener: (type, heard) => { on[type] = heard; },
    registration: { pushManager: { subscribe } },
  };
  class Response { constructor(body, options) { Object.assign(this, { body, ...options }); } }
  const fetch = async (to, options) => {
    sent.push({ to, options });
    if (gone) throw new TypeError("no connection");
    return "from HighWest";
  };
  vm.runInNewContext(read("sw.js"), { self, URL, URLSearchParams, Promise, Response, fetch });
  return { on, sent };
};

test("the worker answers a page only without a connection, and then only to say so", async () => {
  const open = async (worker, request) => {
    let answer;
    worker.on.fetch({ request, respondWith: (a) => { answer = a; } });
    return answer;
  };
  const page = { mode: "navigate", method: "GET" };
  assert.equal(await open(workerOf(), page), "from HighWest");
  const offline = await open(workerOf({ gone: true }), page);
  assert.equal(offline.status, 503);
  assert.match(offline.body, /You're offline.*Try again/s);
  // Files, scripts' own requests and everything that saves go past it.
  for (const other of [{ mode: "no-cors", method: "GET" }, { mode: "cors", method: "GET" }, { mode: "navigate", method: "POST" }]) {
    const worker = workerOf({ gone: true });
    assert.equal(await open(worker, other), undefined);
    assert.equal(worker.sent.length, 0);
  }
  assert.doesNotMatch(read("sw.js"), /caches|indexedDB/);
});

test("the worker tells HighWest when the phone's address changes", async () => {
  const fresh = { toJSON: () => ({ endpoint: "https://push.example/new", keys: { p256dh: "P", auth: "A" } }) };
  const worker = workerOf({ subscribe: async (options) => { assert.equal(options, "same key"); return fresh; } });
  let work;
  worker.on.pushsubscriptionchange({
    oldSubscription: { endpoint: "https://push.example/old", options: "same key" },
    waitUntil: (w) => { work = w; },
  });
  await work;
  assert.equal(worker.sent[0].to, "/phone/renew");
  assert.deepEqual(Object.fromEntries(worker.sent[0].options.body), {
    old: "https://push.example/old", endpoint: "https://push.example/new", p256dh: "P", auth: "A",
  });
});

// app.js opened from the Home Screen. `here` is the address its browser has now, `on` what HighWest knows.
const opened = async ({ here, on, kept = {}, permission = "granted", home = true }) => {
  const store = new Map(Object.entries(kept));
  const invite = { hidden: true };
  const posts = [];
  const badge = [];
  const sub = (endpoint) => ({
    endpoint,
    unsubscribe: async () => { current = null; return true; },
    toJSON: () => ({ endpoint, keys: { p256dh: "P", auth: "A" } }),
  });
  let current = here ? sub(here) : null;
  const pushManager = { getSubscription: async () => current, subscribe: async () => { current = sub("fresh"); return current; } };
  const window = { PushManager: {}, Notification: {} };
  vm.runInNewContext(read("app.js"), {
    window,
    URLSearchParams,
    Notification: { permission },
    localStorage: { getItem: (k) => store.get(k) ?? null, setItem: (k, v) => store.set(k, v), removeItem: (k) => store.delete(k) },
    matchMedia: () => ({ matches: home }),
    document: { hidden: false, querySelector: () => invite, addEventListener() {} },
    navigator: {
      standalone: home,
      setAppBadge: async (n) => { badge.push(n); },
      serviceWorker: { register: async () => {}, getRegistration: async () => ({ pushManager }), ready: Promise.resolve({ pushManager }) },
    },
    fetch: async (url, options) => {
      if (options) posts.push(Object.fromEntries(options.body));
      return { ok: true, json: async () => ({ waiting: 3, key: "K", on }) };
    },
  });
  await new Promise((done) => { setTimeout(done, 5); });
  return { store, invite, posts, badge };
};

test("opening the app shows its number and puts a lost address right, but never one turned off", async () => {
  const fine = await opened({ here: "a", on: { a: true } });
  assert.deepEqual([fine.badge, fine.posts, fine.store.get("hw-phone")], [[3], [], "a"]);
  for (const lost of [
    { here: null, on: { a: true }, kept: { "hw-phone": "a" } },
    { here: "a", on: { a: false }, kept: { "hw-phone": "a" } },
    { here: "b", on: { a: true }, kept: { "hw-phone": "a" } },
  ]) {
    const { posts, store } = await opened(lost);
    assert.deepEqual(posts, [{ old: "a", endpoint: "fresh", p256dh: "P", auth: "A" }]);
    assert.equal(store.get("hw-phone"), "fresh");
  }
  const off = await opened({ here: "a", on: {}, kept: { "hw-invite": "no" } });
  assert.deepEqual([off.posts, off.invite.hidden], [[], true]);
  const never = await opened({ here: null, on: {}, permission: "default" });
  assert.deepEqual([never.posts, never.invite.hidden], [[], false]);
  // Signed out since: asked once more, not turned on by itself.
  const back = await opened({ here: "a", on: {}, kept: { "hw-phone": "a", "hw-invite": "no" } });
  assert.deepEqual([back.posts, back.invite.hidden], [[], false]);
  // In an ordinary tab only one that was on is put right, and nothing is asked.
  const tab = await opened({ here: null, on: { a: true }, kept: { "hw-phone": "a" }, home: false });
  assert.deepEqual([tab.posts.length, tab.invite.hidden], [1, true]);
  const visitor = await opened({ here: null, on: {}, home: false });
  assert.deepEqual([visitor.badge, visitor.invite.hidden], [[], true]);
});

test("a card dragged on a sorted board changes stage and leaves the order alone", () => {
  const drag = (sorted, to) => {
    const on = {};
    const card = new Node({ dataset: { dealId: "7" }, attributes: { draggable: "true" } });
    card.closest = () => card;
    const here = new Node({ dataset: { stage: "1" } });
    here.found.card = card;
    const column = to === "here" ? here : new Node({ dataset: { stage: "2" } });
    const other = new Node({ dataset: { dealId: "9" } });
    other.getBoundingClientRect = () => ({ top: 100, height: 10 });
    const cards = new Node({ found: { ".deal-card[data-deal-id]": [other] } });
    cards.closest = (of) => (of === ".stage-cards" ? cards : column);
    const board = new Node({ dataset: { board: "?owner=mine", ...(sorted ? { sorted: "" } : {}) } });
    board.addEventListener = (type, run) => { on[type] = run; };
    const page = load({ found: { "[data-board]": board } });
    const posted = [];
    page.document.createElement = () => {
      const form = new Node({ inputs: [] });
      form.append = (box) => form.inputs.push([box.name, box.value]);
      form.submit = () => posted.push([form.action, Object.fromEntries(form.inputs)]);
      return form;
    };
    page.document.body = { append() {} };
    on.dragstart({ target: card, dataTransfer: { setData() {} } });
    on.drop({ target: cards, clientY: 0, preventDefault() {} });
    return posted;
  };
  const move = "/pipeline/deals/7/move?owner=mine";
  assert.deepEqual(drag(false, "there"), [[move, { stage_id: "2", before: "9", after: "" }]]);
  assert.deepEqual(drag(true, "there"), [[move, { stage_id: "2", before: "", after: "" }]]);
  assert.deepEqual(drag(true, "here"), []);
});

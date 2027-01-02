"use strict";

const {test} = require("node:test");
const assert = require("node:assert/strict");
const {randomUUID} = require("node:crypto");
const fs = require("node:fs");
const vm = require("node:vm");

const code = name => fs.readFileSync(__dirname + "/extension/" + name, "utf8");
const first = "https://one.example.org";
const other = "https://one.example.org:8443";

function fixture(stored = {}) {
  let now = 10000000;
  let changes = 0;
  const storage = {
    async get() { return structuredClone(stored); },
    async set(next) { Object.assign(stored, structuredClone(next)); },
  };
  const context = vm.createContext({
    browser: {storage: {local: storage}}, crypto: {randomUUID}, URL,
    Date: {now: () => now}, changed() { changes++; },
  });
  const api = vm.runInContext(code("pause.js") + "\ncapturePauses", context);
  async function set(scope, checked, minutes, origin = first) {
    const {revision} = (await api.status(origin))[scope];
    return api.action({scope, checked, minutes, origin, revision});
  }
  return {api, set, stored, storage, now: () => now, changes: () => changes,
    advance(ms) { now += ms; }};
}

test("global and site deadlines survive sleep and restart independently", async () => {
  const f = fixture();
  const {api} = f;
  const initial = await api.snapshot(first);
  const {revision} = (await api.status(first)).site;
  const preselect = api.action({scope: "site", origin: first, revision, checked: false, minutes: 15});
  assert.ok(api.valid(initial));
  await preselect;
  assert.ok(api.valid(initial));
  await f.set("all", true, 0);
  await f.set("site", true, 15);
  assert.equal(await api.snapshot(other), null);
  assert.equal((await api.status(first)).all.until, -1);
  await f.set("all", true, 5);
  const g = fixture(f.stored);
  g.advance(300000);
  assert.ok(await g.api.snapshot(other));
  assert.ok(await g.api.snapshot("http://one.example.org"));
  assert.ok(await g.api.snapshot("https://sub.one.example.org"));
  assert.equal(await g.api.snapshot(first), null);
  const status = await g.api.status(first);
  assert.equal(status.all.until, 0);
  assert.equal(status.all.minutes, 5);
  assert.equal(status.site.until, 10900000);
  await g.set("site", true, 15);
  g.advance(600000);
  assert.equal(await g.api.snapshot(first), null);
  g.advance(300000);
  assert.ok(await g.api.snapshot(first));
  assert.equal((await g.api.status(first)).site.minutes, 15);
  assert.equal((await g.api.status(first)).site.until, 0);
  assert.equal(g.changes(), 1);
});

test("a late popup cannot undo a renewal or revive pre-pause captures", async () => {
  const f = fixture();
  const {api} = f;
  const earlier = await api.snapshot(first);
  const unrelated = await api.snapshot(other);
  await f.set("site", true, 5);
  const {revision} = (await api.status(first)).site;
  await f.set("site", true, 30);
  await assert.rejects(api.action({scope: "site", origin: first, minutes: 0, checked: false, revision}));
  assert.equal((await api.status(first)).site.minutes, 30);
  await f.set("site", false, 30);
  assert.ok(!api.valid(earlier) && api.valid(unrelated));
  const later = await api.snapshot(first);
  await f.set("all", true, 5);
  f.advance(300001);
  assert.ok(!api.valid(later) && !api.valid(unrelated));
  assert.ok(await api.snapshot(first));
});

test("invalid sites and corrupt or failed storage do not grant automatic capture", async () => {
  const f = fixture();
  for (const origin of [null, "", "all", "file://", "about:blank", first + "/", first + ":443",
    "http://u:p@example.org", first + "?key=secret"]) {
    assert.equal((await f.api.status(origin)).site, null);
    assert.equal(await f.api.snapshot(origin), null);
    await assert.rejects(f.api.action({scope: "site", minutes: 5, origin, checked: true}));
  }
  await assert.rejects(f.set("site", true, 3));
  await assert.rejects(f.set("site", "false", 30));
  await f.set("site", true, 0);
  f.storage.set = async () => { throw Error("read only"); };
  await assert.rejects(f.set("site", false, 0));
  assert.equal(await f.api.snapshot(first), null);
  await assert.rejects(fixture({capturePauses: "corrupt"}).api.snapshot(first));
});

test("site preferences are bounded and eviction preserves every active pause", async () => {
  const f = fixture();
  const token = await f.api.snapshot(first);
  await f.set("site", true, 0);
  await f.set("site", false, 15);
  for (let n = 0; n < 128; n++) await f.set("site", true, 0, "https://h" + n + ".example.org");
  await assert.rejects(f.set("site", true, 0, other));
  assert.equal(f.stored.capturePauses.length, 128);
  assert.ok(!f.api.valid(token));
  assert.equal(await f.api.snapshot("https://h0.example.org"), null);
  await f.set("all", true, 30);
  assert.equal(await f.api.snapshot(first), null);
});

test("evicting a preference cannot invalidate an unrelated site's transfer", async () => {
  const f = fixture();
  const busy = await f.api.snapshot(first);
  for (let n = 0; n < 129; n++) await f.set("site", false, 15, "https://p" + n + ".example.org");
  assert.ok(f.api.valid(busy));
  f.api.forget(busy);
  assert.ok(!f.api.valid(busy));
});

test("pending writes block only affected captures and serialize independent edits", async () => {
  const f = fixture();
  const token = await f.api.snapshot(first);
  const elsewhere = await f.api.snapshot(other);
  const {site, all} = await f.api.status(first);
  const change = {origin: first, minutes: 15, checked: true};
  const saving = f.api.action({...change, scope: "site", revision: site.revision});
  assert.ok(!f.api.valid(token) && f.api.valid(elsewhere));
  assert.equal(await f.api.snapshot(first), null);
  await Promise.all([saving, f.api.action({...change, scope: "all", revision: all.revision})]);
  assert.ok(!f.api.valid(elsewhere));
  assert.equal(f.stored.capturePauses.length, 2);
});

function popup() {
  const f = fixture();
  const timers = new Set();
  const calls = [];
  const listeners = {};
  const ui = new Map();
  const element = id => {
    if (!ui.has(id)) ui.set(id, {
      hidden: false, value: "0", textContent: "", classList: {toggle() {}},
      setAttribute(name, value) { this[name] = value; },
      content: {cloneNode() {}}, append() {},
      querySelector(key) { return element(id + " " + key); },
    });
    return ui.get(id);
  };
  const on = name => ({addListener(fn) { listeners[name] = fn; }});
  const document = {hidden: false, getElementById: element,
    addEventListener(name, fn) { listeners[name] = fn; }};
  let granted = false;
  const tab = {id: 1, active: true, url: other + "/original"};
  const browser = {
    tabs: {query: async () => [tab], onUpdated: on("url"), onActivated: on("tab")},
    permissions: {
      async contains() { return granted; },
      async request(args) { calls.push(args); return granted = true; },
      async remove(args) { calls.push(args); granted = false; return true; },
    },
    runtime: {
      connect() { return {onMessage: on("message")}; },
      async sendMessage(msg) {
        if (msg.type === "pauseStatus") return f.api.status(msg.origin);
        if (msg.type === "pause") return f.api.action(msg);
        return {connected: false};
      },
    },
  };
  vm.runInNewContext(code("panel.js"), {
    browser, document, URL, Date: {now: f.now},
    setTimeout(fn) { timers.add(fn); return fn; },
    clearTimeout(fn) { timers.delete(fn); },
  });
  return {...f, tab, element, document, calls, listeners, timers};
}

const flush = () => new Promise(resolve => setImmediate(resolve));

test("one visible timer, independent renewals, expiry, tab switch and permission scope", async () => {
  const f = popup();
  await flush();
  assert.equal(f.element("origin").textContent, other);
  assert.equal(f.timers.size, 0);
  await f.element("grant").onclick();
  await flush();
  await f.element("grant").onclick();
  await flush();
  const origins = ["https://one.example.org/*"];
  assert.deepEqual(structuredClone(f.calls), [{origins}, {origins}]);
  const all = f.element("all input");
  const site = f.element("site input");
  const select = f.element("site select");
  all.checked = true;
  await all.onchange();
  await flush();
  assert.ok(f.element("all .clock").hidden);
  assert.ok(!select.disabled);
  select.value = "15";
  await select.onchange();
  await flush();
  assert.equal(select.value, "15");
  assert.ok(!site.checked);
  site.checked = true;
  await site.onchange();
  await flush();
  assert.equal(f.element("site .clock span").textContent, "15:00");
  f.element("all select").value = "60";
  await f.element("all select").onchange();
  await flush();
  assert.equal(f.element("all .clock span").textContent, "01:00:00");
  assert.equal(f.timers.size, 1);
  f.document.hidden = true;
  f.listeners.visibilitychange();
  assert.equal(f.timers.size, 0);
  f.advance(15 * 60000);
  f.document.hidden = false;
  f.listeners.visibilitychange();
  await flush();
  assert.ok(!site.checked && all.checked);
  assert.equal(select.value, "15");
  assert.equal(f.timers.size, 1);
  await f.set("site", true, 0, other);
  f.listeners.message({type: "refresh"});
  await flush();
  assert.ok(site.checked);
  f.tab.url = "about:config";
  f.listeners.tab();
  await flush();
  assert.ok(site.disabled && select.disabled && !all.disabled);
  assert.ok(f.element("access").hidden);
  f.tab.url = first;
  f.listeners.url(1, {status: "complete"}, f.tab);
  await flush();
  assert.ok(!site.checked && !site.disabled);
  f.tab.url = other;
  site.checked = true;
  await site.onchange();
  await flush();
  assert.equal((await f.api.status(first)).site.until, 0);
  assert.equal((await f.api.status(other)).site.until, -1);
});

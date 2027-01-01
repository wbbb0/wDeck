"use strict";

// Browser events, deadlines and native replies are independently controllable.
// No browser profile, native host, external package or network is required.
const assert = require("node:assert/strict");
const {randomUUID} = require("node:crypto");
const fs = require("node:fs");
const vm = require("node:vm");
const test = require("node:test");
const manifest = require("./extension/manifest.json");
const origin = "https://example.invalid:8443";
const pageUrl = origin + "/index";
const url = origin + "/game.zip";
const site = "https://example.invalid/*";
const tab = {id: 3, incognito: false, url: pageUrl};
const menu = {menuItemId: "wdeck-capture", pageUrl, linkUrl: url, frameId: 0, button: 0};
const panel = "moz-extension://fixture/panel.html";
const tick = () => new Promise(resolve => setImmediate(resolve));
const event = () => {
  const listeners = new Set();
  return {
    addListener(handler) { listeners.add(handler); },
    emit(...args) { return Array.from(listeners, handler => handler(...args))[0]; },
  };
};
const item = (id, extra = {}) => ({
  id, startTime: "2026-09-02T12:00:00Z", incognito: false,
  filename: "/private/sub/file.zip", bytesReceived: 4, totalBytes: -1,
  state: "in_progress", url: url + "?private=1", referrer: pageUrl, ...extra,
});
const complete = {state: "complete", exists: true};
const started = Date.parse(item(1).startTime);

async function fixture({stored = {}, allowed = true, origins = [site], files = new Map()} = {}) {
  const ports = [], offers = [], calls = [], tabs = [], menus = new Map(), timers = new Set();
  const permissions = {
    onAdded: event(), onRemoved: event(),
    async contains(request) { return request.origins ? origins.includes(request.origins[0]) : allowed; },
    async getAll() { return {origins, permissions: allowed ? ["downloads"] : []}; },
  };
  const downloads = {
    onCreated: event(), onChanged: event(), onErased: event(),
    async search(query) {
      assert.deepEqual(Object.keys(query), ["id"]);
      calls.push(["search", query.id]);
      return files.has(query.id) ? [{...files.get(query.id)}] : [];
    },
    async download({url}) { calls.push(["download", url]); },
    async pause(id) { calls.push(["pause", id]); Object.assign(files.get(id), {paused: true, canResume: true}); },
    async resume(id) { calls.push(["resume", id]); Object.assign(files.get(id), {paused: false, canResume: false}); },
    async cancel(id) { calls.push(["cancel", id]); Object.assign(files.get(id), {state: "interrupted", error: "USER_CANCELED"}); },
    async show(id) { calls.push(["show", id]); },
  };
  const runtime = {
    id: manifest.browser_specific_settings.gecko.id,
    onInstalled: event(), onStartup: event(), onMessage: event(), onConnect: event(),
    getURL: () => panel,
    async sendMessage() {},
    connectNative(host) {
      assert.equal(host, "wdeck.downloads");
      const port = {
        onMessage: event(), onDisconnect: event(), messages: [],
        disconnect() { port.closed = true; },
        postMessage(data) { port.messages.push(structuredClone(data)); },
      };
      ports.push(port);
      return port;
    },
    async sendNativeMessage(host, data) {
      offers.push({host, data: structuredClone(data)});
      if (runtime.response instanceof Error) throw runtime.response;
      return runtime.response;
    },
  };
  const browser = {
    runtime, permissions, downloads,
    action: {async setTitle() {}, async setBadgeText({text}) { browser.badge = text; }},
    menus: {
      onShown: event(), onClicked: event(), async refresh() {},
      async removeAll() { menus.clear(); },
      create(config) {
        assert.ok(!menus.has(config.id), "duplicate Firefox menu ID");
        menus.set(config.id, structuredClone(config));
      },
      async update(id, config) { Object.assign(menus.get(id), config); },
    },
    storage: {local: {
      async get(keys) { return structuredClone(Object.fromEntries([keys].flat().map(k => [k, stored[k]]))); },
      async set(values) { Object.assign(stored, structuredClone(values)); },
      async remove(key) { delete stored[key]; },
    }},
    tabs: {
      async get(id) { return id === tab.id ? tab : null; },
      async create(options) { tabs.push(structuredClone(options)); return {id: 8}; },
    },
  };
  let offset = 0;
  class Clock extends Date { static now() { return Date.now() + offset; } }
  const context = vm.createContext({
    Date: Clock,
    browser, URL, TextEncoder, crypto: {randomUUID}, queueMicrotask,
    setTimeout(fn, ms) { const timer = {fn, ms}; timers.add(timer); return timer; },
    clearTimeout(timer) { timers.delete(timer); },
  });
  for (const file of manifest.background.scripts) {
    vm.runInContext(fs.readFileSync(__dirname + "/extension/" + file, "utf8"), context, {filename: file});
  }
  runtime.onInstalled.emit();
  await tick();
  const result = {
    browser, runtime, stored, files, offers, menus, downloads, timers, ports, tabs, calls,
    advance(ms) { offset += ms; },
    click(info = menu, source = tab) {
      browser.menus.onShown.emit(info, source);
      return browser.menus.onClicked.emit(info, source);
    },
    async run(ms) {
      const timer = [...timers].find(t => t.ms === ms);
      assert.ok(timer, "missing timer " + ms);
      timers.delete(timer);
      timer.fn();
      await tick();
    },
    config: {show: true, period: 0, mode: "auto", ready: true, rules: [url], grant: randomUUID(), lease: randomUUID()},
    get port() { return ports.at(-1); },
    get messages() { return this.port.messages; },
    send(data) { this.port.onMessage.emit({generation: this.generation, ...data}); },
    async welcome(config = {}) {
      this.generation = randomUUID();
      this.send({type: "welcome", version: 2});
      await this.configure(config);
    },
    async configure(config) {
      Object.assign(this.config, config);
      this.send({type: "config", ...this.config});
      await tick();
    },
    panel(message, id, sender = {}) {
      return runtime.onMessage.emit(message, {
        id: runtime.id, url: panel + (id ? "#choose" : ""),
        tab: id ? {id, incognito: false} : undefined, ...sender,
      });
    },
    async allow(value) {
      allowed = value;
      (value ? permissions.onAdded : permissions.onRemoved).emit({permissions: ["downloads"]});
      await tick();
    },
    async create(file) {
      files.set(file.id, file);
      downloads.onCreated.emit(file);
      await tick();
    },
  };
  return result;
}

test("MV3 default permissions and one-shot send remain independent of new capabilities", async () => {
  assert.equal(manifest.version, "2.0");
  assert.equal(manifest.incognito, "not_allowed");
  assert.deepEqual(manifest.permissions, ["menus", "nativeMessaging", "storage"]);
  assert.deepEqual(manifest.optional_permissions, ["downloads"]);
  assert.ok(!manifest.host_permissions && !manifest.content_scripts);
  const f = await fixture({allowed: false, origins: []});
  assert.equal(f.messages[0].downloads, false);
  const explicit = f.menus.get("wdeck-download");
  assert.equal(explicit.title, "用 wDeck 下载");
  assert.deepEqual(explicit.contexts, ["link"]);
  assert.deepEqual(explicit.targetUrlPatterns, ["http://*/*", "https://*/*"]);
  const linkUrl = "https://example.invalid/file?signature=A%2fb&x=1#private";
  const info = {menuItemId: explicit.id, linkUrl, pageUrl: "https://other.invalid/"};
  await f.click(info, {...tab, incognito: true});
  await f.click(info, null);
  await f.click(info, {id: tab.id});
  await f.click({...info, menuItemId: "other"});
  for (const linkUrl of [undefined, "file:///tmp/a", "blob:https://example.invalid/a",
                         "javascript:void(0)", "https://user:pass@example.invalid/",
                         "https://[broken", "http://example.invalid/" + "x".repeat(16384)]) {
    await f.click({...info, linkUrl});
  }
  assert.deepEqual(f.offers, []);
  for (const response of [new Error("host unavailable"), {accepted: false}, undefined, {accepted: true}]) {
    f.runtime.response = response;
    await f.click(info);
    assert.equal(f.browser.badge, response?.accepted ? "" : "!");
    assert.deepEqual(f.offers.splice(0), [{host: "wdeck.downloads", data: {url: linkUrl.split("#")[0]}}]);
  }
});

test("reconnects stop after finite backoff and ignore stale or incompatible ports", async () => {
  const f = await fixture();
  const first = f.port;
  for (const delay of [3000, 15000, 60000]) {
    f.port.onDisconnect.emit();
    await f.run(delay);
  }
  first.onMessage.emit({type: "welcome", version: 2, generation: randomUUID()});
  f.port.onDisconnect.emit();
  assert.equal(f.timers.size, 0);
  await f.panel({type: "status", retry: true});
  await tick();
  assert.equal(f.ports.length, 5);
  f.send({type: "welcome", version: 1, generation: randomUUID()});
  assert.ok(f.port.closed);
  assert.equal(f.timers.size, 0);
});

test("no history enumeration, no private or unknown items, no URL or path, no idle timer", async () => {
  const f = await fixture();
  f.files.set(1, item(1, complete));
  await f.welcome();
  assert.deepEqual(f.messages.map(m => m.type), ["hello", "begin", "end"]);
  assert.deepEqual(f.calls, []);
  await f.create(item(2, {incognito: true}));
  await f.create(item(3, {incognito: undefined}));
  await f.create(item(4, {startTime: "invalid"}));
  await f.create(item(5));
  assert.deepEqual(f.calls, [["search", 5]]);
  assert.deepEqual(f.messages.at(-1), {
    generation: f.generation, grant: f.config.grant, seq: 3, type: "item", id: 5, started,
    name: "file.zip", received: 4, total: null, state: "active", resumable: false,
    exists: false, private: false,
  });
  assert.doesNotMatch(JSON.stringify(f.stored), /file\.zip|example|private/);
  assert.equal(f.timers.size, 0);
  await f.configure({period: 500});
  await f.run(500);
  assert.equal(f.messages.length, 4);
  await f.configure({period: 2000});
  f.files.get(5).bytesReceived = 8;
  await f.run(2000);
  assert.equal(f.messages.at(-1).received, 8);
  Object.assign(f.files.get(5), complete);
  f.downloads.onChanged.emit({id: 5});
  await tick();
  assert.equal(f.messages.at(-1).state, "complete");
  assert.equal(f.timers.size, 0);
  f.downloads.onErased.emit(5);
  assert.equal(f.messages.at(-1).type, "erase");
});

test("same-link transfers, persisted identity, reused ID, grant rotation and permission revocation", async () => {
  const f = await fixture();
  await f.welcome();
  await f.create(item(1));
  await f.create(item(2));
  const g = await fixture(f);
  f.files.set(1, item(1, {startTime: "2026-09-02T13:00:00Z"}));
  f.files.set(2, item(2, complete));
  await g.welcome(f.config);
  assert.deepEqual(f.messages[0], g.messages[0]);
  assert.deepEqual(g.messages.map(m => m.type), ["hello", "begin", "item", "end"]);
  assert.equal(g.messages[2].id, 2);
  assert.equal(g.messages[2].state, "complete");
  await g.configure({grant: randomUUID()});
  assert.deepEqual(g.messages.slice(-2).map(m => m.type), ["begin", "end"]);
  await g.create(item(9));
  const epoch = g.messages[0].epoch;
  await g.allow(false);
  assert.ok(g.ports[0].closed);
  assert.equal(g.stored.admitted, undefined);
  await g.welcome();
  assert.equal(g.messages[0].downloads, false);
  await g.allow(true);
  assert.notEqual(g.messages[0].epoch, epoch);
  await g.welcome();
  assert.deepEqual(g.messages.map(m => m.type), ["hello", "begin", "end"]);
});

test("readback precedes control receipt, even on failure, duplicate and stale commands cannot replay", async () => {
  const f = await fixture();
  await f.welcome();
  await f.create(item(4));
  const control = async (action, extra = {}) => {
    const command = randomUUID();
    const data = {type: "control", expires: Date.now()+4900, grant: f.config.grant, command, action, id: 4, started, ...extra};
    f.send(data);
    f.send(data);
    await tick();
    return f.messages.at(-1);
  };
  const initial = f.calls.length;
  await control("pause", {generation: randomUUID()});
  await control("pause", {grant: randomUUID()});
  assert.equal((await control("pause", {started: started + 1})).ok, false);
  assert.equal(f.calls.length, initial);
  for (const [action, state] of [["pause", "paused"], ["resume", "active"], ["cancel", "cancelled"]]) {
    assert.equal((await control(action)).ok, true);
    assert.equal(f.messages.at(-2).state, state);
    assert.equal(f.calls.filter(([call]) => call === action).length, 1);
  }
  assert.equal((await control("show")).ok, false);
  await f.create(item(7, complete));
  assert.equal((await control("show", {id: 7})).ok, true);
  assert.equal((await control("check", {id: 7})).ok, true);
  f.files.get(7).exists = false;
  assert.equal((await control("check", {id: 7})).ok, false);
  assert.equal(f.messages.at(-2).exists, false);
  await f.create(item(8));
  f.downloads.pause = async () => { throw new Error("permission denied"); };
  assert.equal((await control("pause", {id: 8})).ok, false);
  assert.equal(f.messages.at(-2).state, "active");
});

test("a late progress search cannot overwrite a concurrent completion or reused identity", async () => {
  const f = await fixture();
  await f.welcome({period: 500});
  await f.create(item(1));
  const search = f.downloads.search;
  let release;
  f.downloads.search = () => new Promise(resolve => { release = resolve; });
  await f.run(500);
  f.files.set(1, item(1, complete));
  f.downloads.onChanged.emit({id: 1});
  f.downloads.search = search;
  release([item(1, {bytesReceived: 100})]);
  await tick();
  await f.run(25);
  assert.deepEqual(f.messages.filter(m => m.type === "item").map(m => m.state), ["active", "complete"]);
  f.files.set(1, item(1, {startTime: "2026-09-03T13:00:00Z"}));
  f.downloads.onChanged.emit({id: 1});
  await tick();
  assert.equal(f.messages.at(-1).type, "erase");
});

test("overflow is visible and persisted identity and timer budgets stay bounded", async () => {
  const f = await fixture();
  await f.welcome();
  for (let i=0; i<65; i++) await f.create(item(i));
  const end = f.messages.at(-1);
  assert.equal(end.type, "end");
  assert.equal(end.overflow, true);
  assert.equal(end.reconciled, true);
  assert.equal(f.stored.admitted.refs.length, 64);
  for (let i=65; i<270; i++) await f.create(item(i, complete));
  assert.equal(f.stored.admitted.refs.length, 264);
  assert.equal(f.timers.size, 0);
  const seq = f.messages.slice(1).map(m => m.seq);
  assert.deepEqual(seq, seq.map((_, i) => i + 1));
});

test("capture requires an authorized public top-level, same-origin exact menu gesture", async () => {
  const f = await fixture();
  await f.welcome({show: false});
  f.browser.menus.onShown.emit(menu, tab);
  assert.equal(f.menus.get("wdeck-capture").visible, true);
  for (const change of [
    {frameId: 1}, {frameId: undefined}, {pageUrl: undefined}, {pageUrl: "https://example.invalid/"},
    {pageUrl: "https://other.invalid/"}, {button: 1}, {modifiers: ["Alt"]},
    {linkUrl: url + "?once=1"}, {linkUrl: url + "#part"}, {linkUrl: "blob:" + url},
    {linkUrl: "https://user:pass@example.invalid:8443/game.zip"}, {linkUrl: url + "2"},
  ]) await f.click({...menu, ...change});
  await f.click(menu, {...tab, incognito: true});
  await f.click(menu, {id: tab.id});
  await f.configure({mode: "off"});
  await f.click();
  await f.configure({mode: "auto", ready: false});
  await f.click();
  assert.equal(f.messages.length, 1);
  const denied = await fixture({origins: []});
  await denied.welcome({show: false});
  await denied.click();
  assert.equal(denied.messages.length, 1);
  assert.equal(f.calls.length, 0);
  assert.equal(f.panel({type: "status"}, undefined, {url: pageUrl}), undefined);
});

test("exclusive gesture reserves once, honors rejection and rechecks policy before commit", async () => {
  const f = await fixture();
  await f.welcome({show: false});
  for (const scenario of ["reject", "accept", "site"]) {
    const work = f.click();
    await tick();
    const {request} = f.messages.at(-1);
    const expiration = f.messages.at(-1).expires;
    assert.ok(expiration > Date.now() && expiration <= Date.now()+3500);
    assert.deepEqual(f.messages.at(-1), {
      type: "reserve", request, generation: f.generation, url, origin, lease: f.config.lease, expires: expiration,
    });
    assert.equal(f.stored.handoff, request);
    f.send({type: "reserved", ok: true, request: randomUUID()});
    f.send({type: "reserved", ok: true, request, generation: randomUUID()});
    if (scenario === "site") f.browser.permissions.onRemoved.emit({origins: [site]});
    f.send({type: "reserved", ok: scenario !== "reject", request});
    await tick();
    if (scenario === "accept") {
      assert.deepEqual(f.messages.at(-1), {
        type: "commit", generation: f.generation, request, lease: f.config.lease, expires: f.messages.at(-1).expires,
      });
      f.send({type: "committed", request, ok: true, status: "queued"});
    } else assert.equal(f.messages.at(-1).type, "reserve");
    await work;
    assert.equal(f.stored.handoff, scenario === "site" ? request : undefined);
  }
  assert.deepEqual(f.calls, []);
});

test("lost commit reply preserves only the request key and manual query cannot replay", async () => {
  const f = await fixture();
  await f.welcome({show: false});
  const work = f.click();
  await tick();
  const {request} = f.messages.at(-1);
  f.send({type: "reserved", ok: true, request});
  await tick();
  assert.equal(f.messages.at(-1).type, "commit");
  f.port.onDisconnect.emit();
  await work;
  const g = await fixture(f);
  await g.welcome({show: false});
  assert.equal((await g.panel({type: "status"})).query, true);
  await g.click();
  assert.equal(g.messages.length, 1);
  const action = g.panel({type: "query"});
  await tick();
  assert.deepEqual(g.messages.at(-1), {generation: g.generation, type: "query", request});
  g.send({type: "committed", request, status: "pending", ok: true});
  await action;
  assert.equal(g.stored.handoff, undefined);
  assert.deepEqual(g.calls, []);
});

test("choice is limited to its own tab, is single-use and has no network default on dismissal", async () => {
  const f = await fixture();
  await f.welcome({mode: "ask", show: false});
  await f.click();
  assert.equal(f.messages.length, 1);
  assert.deepEqual(f.tabs, [{active: true, url: panel+"#choose"}]);
  assert.equal((await f.panel({type: "status"}, 8)).choice.origin, origin);
  const by = {type: "choose", by: "firefox"};
  await f.panel(by, 9);
  assert.equal(f.calls.length, 0);
  await Promise.all([f.panel(by, 8), f.panel(by, 8)]);
  assert.deepEqual(f.calls, [["download", url]]);
  await f.click();
  await f.run(30000);
  await f.panel({type: "choose", by: "wdeck"}, 8);
  assert.equal(f.messages.length, 1);
  await f.click();
  const work = f.panel({type: "choose", by: "wdeck"}, 8);
  await tick();
  assert.equal(f.messages.at(-1).type, "reserve");
  await f.run(4000);
  await work;
  assert.ok(f.stored.handoff);
  assert.equal(f.calls.length, 1);
});

test("a lost grant during control validation cannot issue a command or leak a stale receipt", async () => {
  const f = await fixture();
  await f.welcome();
  await f.create(item(1));
  let release;
  f.downloads.search = () => new Promise(resolve => { release = resolve; });
  f.send({type: "control", expires: Date.now()+4900, grant: f.config.grant, command: randomUUID(), action: "pause", id: 1, started});
  await f.configure({show: false, grant: randomUUID()});
  release([item(1)]);
  await tick();
  assert.deepEqual(f.calls, [["search", 1]]);
  assert.ok(!f.messages.some(m => m.type === "result"));
  assert.equal(f.stored.admitted, undefined);
});

test("wake-up events before the handshake require the same permission epoch and grant", async () => {
  const f = await fixture();
  await f.welcome();
  const g = await fixture(f);
  await g.create(item(1, complete));
  await g.welcome(f.config);
  assert.equal(g.messages[2].id, 1);
  const h = await fixture(g);
  await h.create(item(2, complete));
  await h.welcome({grant: randomUUID()});
  assert.deepEqual(h.messages.map(m => m.type), ["hello", "begin", "end"]);
  assert.deepEqual(h.calls, []);
});

test("failed reconciliation disconnects instead of inventing a completed or erased item", async () => {
  const f = await fixture();
  await f.welcome();
  await f.create(item(1));
  const g = await fixture(f);
  g.downloads.search = async () => { throw new Error("unavailable"); };
  await g.welcome(f.config);
  assert.ok(g.port.closed);
  assert.deepEqual(g.messages.map(m => m.type), ["hello"]);
  assert.deepEqual(g.stored.admitted.refs, [[1, started]]);
});

test("a slow transfer that finishes after 200 shorter ones evicts the oldest completed identity", async () => {
  const f = await fixture();
  await f.welcome();
  await f.create(item(0));
  for (let i=1; i<=200; i++) await f.create(item(i, complete));
  Object.assign(f.files.get(0), complete);
  f.downloads.onChanged.emit({id: 0});
  await tick();
  assert.equal(f.messages.at(-2).type, "erase");
  assert.equal(f.messages.at(-2).id, 1);
  assert.equal(f.messages.at(-1).id, 0);
  assert.equal(f.messages.at(-1).state, "complete");
  assert.equal(f.stored.admitted.refs.length, 200);
  assert.equal(f.stored.admitted.refs.at(-1)[0], 0);
});

test("Firefox pause and resume keep the initial key across a new attempt, even before resume settles", async () => {
  const f = await fixture();
  await f.welcome();
  await f.create(item(4, {state: "interrupted", paused: true, canResume: true, error: "USER_CANCELED"}));
  assert.equal(f.messages.at(-1).state, "paused");
  f.downloads.resume = id => {
    f.files.set(id, item(id, {startTime: "2026-09-02T12:01:00Z"}));
    f.downloads.onChanged.emit({id, state: {previous: "interrupted", current: "in_progress"}});
    return new Promise(() => {});
  };
  f.send({type: "control", action: "resume", command: randomUUID(), expires: Date.now()+4900,
    id: 4, started, grant: f.config.grant});
  await tick();
  assert.equal(f.messages.at(-1).type, "result");
  assert.equal(f.messages.at(-1).ok, true);
  assert.equal(f.messages.at(-2).state, "active");
  assert.equal(f.messages.at(-2).started, started);
  assert.equal(f.timers.size, 0);
  const g = await fixture(f);
  await g.welcome(f.config);
  assert.equal(g.messages[2].state, "active");
  assert.equal(g.messages[2].started, started);
});

test("a stale control is rejected before the read and again before touching the download", async () => {
  const f = await fixture();
  await f.welcome();
  await f.create(item(9));
  const pause = expires => f.send({type: "control", action: "pause", grant: f.config.grant,
    id: 9, started, command: randomUUID(), expires});
  for (const expires of [undefined, 0, Date.now()-1, Date.now()+6000]) {
    pause(expires);
    assert.equal(f.messages.at(-1).ok, false);
  }
  assert.equal(f.calls.length, 1);
  const search = f.downloads.search;
  f.downloads.search = async query => { f.advance(6000); return search(query); };
  pause(Date.now()+4900);
  await tick();
  assert.ok(!f.calls.some(([action]) => action === "pause"));
  assert.equal(f.messages.at(-1).ok, false);
});

test("changed lease blocks a reserved action even when rules and mode are identical", async () => {
  const f = await fixture();
  await f.welcome({show: false});
  const click = f.click();
  await tick();
  const request = f.messages.at(-1).request;
  await f.configure({lease: randomUUID()});
  f.send({type: "reserved", ok: true, request});
  await click;
  assert.equal(f.messages.at(-1).type, "reserve");
  assert.equal(f.stored.handoff, request);
});

test("an older sample cannot consume the resume transition of a newer attempt", async () => {
  const f = await fixture();
  await f.welcome();
  const paused = item(4, {state: "interrupted", paused: true, canResume: true, error: "USER_CANCELED"});
  await f.create(paused);
  let release;
  const search = f.downloads.search;
  f.downloads.search = () => new Promise(resolve => { release = resolve; });
  f.downloads.onChanged.emit({id: 4});
  f.files.set(4, item(4, {startTime: "2026-09-02T12:01:00Z"}));
  f.downloads.onChanged.emit({id: 4, state: {previous: "interrupted", current: "in_progress"}});
  f.downloads.search = search;
  release([paused]);
  await tick();
  await f.run(25);
  assert.equal(f.messages.at(-1).state, "active");
  assert.equal(f.messages.at(-1).started, started);
  assert.deepEqual(f.stored.admitted.refs, [[4, started, started + 60000]]);
});

test("successful pause and cancel API calls still require matching readback", async () => {
  const f = await fixture();
  await f.welcome();
  await f.create(item(4));
  for (const action of ["pause", "cancel"]) {
    f.downloads[action] = async () => {};
    f.send({type: "control", action, command: randomUUID(), expires: Date.now()+4900,
      id: 4, started, grant: f.config.grant});
    await tick();
    assert.equal(f.messages.at(-2).state, "active");
    assert.equal(f.messages.at(-1).ok, false);
  }
});

test("reconnect drains a superseded initial read before declaring the snapshot complete", async () => {
  const f = await fixture();
  await f.welcome();
  await f.create(item(4));
  const g = await fixture(f);
  const search = g.downloads.search;
  let release;
  g.downloads.search = () => new Promise(resolve => { release = resolve; });
  await g.welcome(f.config);
  g.files.set(4, item(4, complete));
  g.downloads.onChanged.emit({id: 4});
  g.downloads.search = search;
  release([item(4)]);
  await tick();
  assert.deepEqual(g.messages.map(m => m.type), ["hello", "begin", "item", "end"]);
  assert.equal(g.messages[2].state, "complete");
  assert.equal(g.messages[3].overflow, false);
});

test("continual invalidation during initial reads reports incomplete reconciliation within a budget", async () => {
  const f = await fixture();
  await f.welcome();
  await f.create(item(4));
  const g = await fixture(f);
  const search = g.downloads.search;
  g.downloads.search = query => {
    g.downloads.onChanged.emit(query);
    return search(query);
  };
  await g.welcome(f.config);
  assert.equal(g.messages.at(-1).type, "end");
  assert.equal(g.messages.at(-1).overflow, true);
  assert.equal(g.messages.at(-1).reconciled, false);
  assert.ok(g.calls.length <= 3);
});

test("a visible ask menu cannot become an automatic transfer after a policy switch", async () => {
  const f = await fixture();
  await f.welcome({mode: "ask", show: false});
  f.browser.menus.onShown.emit(menu, tab);
  await f.configure({mode: "auto", lease: randomUUID()});
  await f.browser.menus.onClicked.emit(menu, tab);
  assert.equal(f.messages.length, 1);
  assert.equal(f.calls.length, 0);
});

test("a complete basename preserves the .part suffix and lossy labels never authorize a file", async () => {
  const f = await fixture();
  await f.welcome();
  const names = ["x".repeat(124) + ".zip.part", "x".repeat(250) + ".part",
    "文".repeat(83) + ".7z", "🎮".repeat(62) + ".part"];
  let id = 0;
  for (const leaf of names) {
    await f.create(item(++id, {...complete, filename: "/directory/" + leaf}));
    assert.equal(f.messages.at(-1).name, leaf);
    assert.equal(f.messages.at(-1).exists, true);
  }
  for (const leaf of ["", ".", "..", "file.zip ", "a\u202eb", "a\u0000b", "a\\b",
                      "文".repeat(171), "x".repeat(513)]) {
    await f.create(item(++id, {...complete, filename: "/directory/" + leaf}));
    const report = f.messages.at(-1);
    assert.equal(report.exists, false);
    assert.ok(Buffer.byteLength(report.name) <= 512);
    assert.doesNotMatch(report.name, /[\\/\p{Cc}\p{Cf}]/u);
  }
});

test("extension reload replaces its persisted Firefox menus without duplicating IDs", async () => {
  const f = await fixture();
  await f.runtime.onInstalled.emit({reason: "update"});
  assert.deepEqual([...f.menus.keys()], ["wdeck-download", "wdeck-capture"]);
  assert.equal(f.menus.get("wdeck-capture").visible, false);
});

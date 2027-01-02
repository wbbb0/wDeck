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
const menu = {menuItemId: "wdeck-download", pageUrl, linkUrl: url, frameId: 0, button: 0};
const panel = "moz-extension://fixture/panel.html";
const tick = () => new Promise(resolve => setImmediate(resolve));
const event = () => {
  const listeners = new Set();
  return {
    addListener(handler) { listeners.add(handler); },
    hasListener(handler) { return listeners.has(handler); },
    emit(...args) { return Array.from(listeners, handler => handler(...args))[0]; },
  };
};
const request = (extra = {}) => ({
  originUrl: pageUrl, url, method: "GET", tabId: tab.id, frameId: 0, type: "main_frame",
  requestId: "r", incognito: false, ...extra,
});
const header = (value, name = "Content-Disposition") => ({name, value});
const response = (extra = {}) => request({
  statusCode: 200, responseHeaders: [header('attachment; filename="sample.zip"')], ...extra,
});

async function fixture({stored = {}, allowed = true, origins = [site], pause = true} = {}) {
  const ports = [], offers = [], menus = new Map(), timers = new Set();
  const permissions = {
    onAdded: event(), onRemoved: event(),
    async getAll() { return {origins}; },
    async remove() { origins = []; return true; },
    async contains(request) {
      return allowed && request.origins.every(origin => origins.includes(origin));
    },
  };
  const webRequest = {
    onBeforeRequest: event(), onBeforeRedirect: event(), onHeadersReceived: event(),
    onResponseStarted: event(), onCompleted: event(), onErrorOccurred: event(),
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
    runtime, permissions, webRequest,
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
      async remove(keys) { for (const key of [keys].flat()) delete stored[key]; },
    }},
    tabs: {onRemoved: event(), async get(id) { return id === tab.id ? tab : null; }},
  };
  let paused = false, epoch = 0;
  const capturePauses = {
    async snapshot(origin) { return paused ? null : {epoch, origin}; },
    forget() {},
    valid(token) { return !paused && token.epoch === epoch; },
    async action(msg) { epoch++; paused = msg.paused; },
    async status(origin) { return {origin, paused}; },
  };
  let offset = 0;
  class Clock extends Date { static now() { return Date.now() + offset; } }
  const context = vm.createContext({
    Date: Clock, capturePauses: pause ? capturePauses : undefined,
    browser, URL, TextEncoder, crypto: {randomUUID}, queueMicrotask,
    setTimeout(fn, ms) { const timer = {fn, ms}; timers.add(timer); return timer; },
    clearTimeout(timer) { timers.delete(timer); },
  });
  for (const file of manifest.background.scripts) {
    if (file === "pause.js") continue;
    vm.runInContext(fs.readFileSync(__dirname + "/extension/" + file, "utf8"), context, {filename: file});
  }
  runtime.onInstalled.emit();
  await tick();
  const result = {
    browser, runtime, stored, offers, menus, timers, ports, webRequest,
    advance(ms) { offset += ms; },
    click(info = menu, source = tab) { return browser.menus.onClicked.emit(info, source); },
    begin(extra = {}) { webRequest.onBeforeRequest.emit(request(extra)); },
    headers(extra = {}) { return webRequest.onHeadersReceived.emit(response(extra)); },
    error(extra = {}) { webRequest.onErrorOccurred.emit(request({error: "NS_ERROR_ABORT", ...extra})); },
    messagesOf(type) { return this.messages.filter(x => x.type === type); },
    async run(ms) {
      const timer = [...timers].find(t => t.ms === ms);
      assert.ok(timer, "missing timer " + ms);
      timers.delete(timer);
      timer.fn();
      await tick();
    },
    config: {ready: true, lease: randomUUID()},
    get port() { return ports.at(-1); },
    get messages() { return this.port.messages; },
    send(data) { this.port.onMessage.emit({generation: this.generation, ...data}); },
    async welcome(config = {}) {
      this.generation = randomUUID();
      this.send({type: "welcome", version: 3});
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
    reply(type, ack = {}) {
      const [reservation] = this.messagesOf("reserve");
      this.send({type, request: reservation.request, ok: true, ...ack});
    },
  };
  return result;
}

test("MV3 default permissions and one-shot send remain independent of new capabilities", async () => {
  assert.equal(manifest.version, "3.0");
  assert.equal(manifest.incognito, "not_allowed");
  assert.deepEqual(manifest.permissions, [
    "menus", "nativeMessaging", "storage", "activeTab", "webRequest", "webRequestBlocking",
  ]);
  assert.deepEqual(manifest.optional_host_permissions, ["http://*/*", "https://*/*"]);
  assert.equal(manifest.optional_permissions, undefined);
  assert.ok(!manifest.host_permissions && !manifest.content_scripts);
  const f = await fixture({allowed: false, origins: []});
  assert.deepEqual(f.messages[0], {type: "hello", version: 3, profile: f.stored.profile});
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

async function ready(options) {
  const f = await fixture(options);
  await f.welcome();
  return f;
}

async function held(f, extra = {}) {
  f.begin(extra);
  const decision = f.headers(extra);
  await tick();
  const reserve = f.messagesOf("reserve")[0];
  assert.ok(reserve);
  assert.equal(f.messagesOf("commit").length, 0);
  return {decision, reserve};
}

async function arm(f, extra = {}) {
  const {decision, reserve} = await held(f, extra);
  f.reply("reserved");
  assert.equal((await decision).cancel, true);
  assert.equal(f.messagesOf("commit").length, 0);
  return reserve;
}

test("only the exact Firefox cancellation confirms one reservation", async () => {
  const f = await ready();
  const r = await arm(f);
  assert.deepEqual(r, {
    type: "reserve", url, name: "sample.zip", original: url, origin, lease: f.config.lease,
    request: r.request, generation: f.generation, expires: r.expires,
  });
  assert.ok(r.expires > Date.now() && r.expires <= Date.now() + 3500);
  assert.ok(!JSON.stringify(f.stored).includes(origin));
  f.error({requestId: "other"});
  assert.equal(f.messagesOf("commit").length, 0);
  f.error();
  await tick();
  assert.equal(f.stored.handoff, r.request);
  assert.equal(f.messagesOf("commit")[0].request, r.request);
  f.error();
  f.reply("committed", {status: "queued"});
  await tick();
  assert.equal(f.messagesOf("commit").length, 1);
  assert.equal(f.stored.handoff, undefined);
  assert.equal(f.timers.size, 0);
});

test("ordinary redirects retain the original site and first URL, never a referrer path", async () => {
  const cdn = "https://cdn.invalid";
  const f = await ready({origins: [site, cdn + "/*"]});
  const redirected = cdn + "/releases/17?download=1&lang=en-US&v=1.0";
  f.begin();
  assert.equal(f.headers({statusCode: 302}), undefined);
  f.webRequest.onBeforeRedirect.emit(request({redirectUrl: redirected}));
  f.begin({url: redirected});
  const decision = f.headers({
    url: redirected,
    responseHeaders: [header("attachment; filename=test.zip; filename*=UTF-8''%E6%B8%B8%E6%88%8F.7z")],
  });
  await tick();
  const r = f.messagesOf("reserve")[0];
  assert.equal(r.original, url);
  assert.equal(r.url, redirected);
  assert.equal(r.name, "游戏.7z");
  assert.equal(r.origin, origin);
  f.reply("reserved");
  assert.equal((await decision).cancel, true);
  f.error({url: redirected});
  await tick();
  f.reply("committed", {status: "pending"});
  await tick();
  assert.equal(f.stored.handoff, undefined);
});

test("attachment and corroborated binary names do not require a minimum size", async () => {
  const mime = value => header(value, "content-type");
  for (const [path, responseHeaders, name] of [
    ["download", [header("attachment"), header("3", "content-length")], "download"],
    ["a.zip", [mime("application/zip")], "a.zip"],
    ["a.RAR", [mime("application/vnd.rar")], "a.RAR"],
    ["a.7z", [mime("application/x-7z-compressed")], "a.7z"],
    ["a.exe", [mime("application/octet-stream")], "a.exe"],
    ["a.iso", [mime("application/x-iso9660-image")], "a.iso"],
    ["download/", [header("attachment")], ""],
    ["download", [header('attachment; filename="文件 1"')], "文件 1"],
  ]) {
    const f = await ready();
    const r = await arm(f, {url: origin + "/" + path, responseHeaders});
    assert.equal(r.name, name);
  }
});

test("skip private, non-navigation, unsafe URLs, ambiguous names, pages and previews", async () => {
  const f = await ready();
  const skips = [
    {incognito: true}, {incognito: undefined}, {method: "POST"}, {frameId: 1},
    {tabId: -1}, {tabId: 42}, {originUrl: undefined}, {originUrl: "about:blank"},
    {originUrl: "https://user@example.invalid/"}, {originUrl: "https://other.invalid/"},
    {statusCode: 206}, {statusCode: 404}, {fromCache: true},
    ...["image", "script", "sub_frame", "xmlhttprequest", "font"].map(type => ({type})),
    ...["blob:https://example.invalid/x", "file:///tmp/game.zip",
        "https://secret@example.invalid/item", url + "#token",
        ...["test.BMP", "img.svgz", "font.eot", "script.cjs", "game.xpi", "game.js", "login.html", "image.svg", "folder/%00name", "a%2fb",
            "a%5Cb", "a?token=private", "file?sig=1", "a?v=1&v=2", "a?download=%31",
            "a?dl=1&", "a?" + "v=1&".repeat(1200)].map(path => origin + "/" + path)]
      .map(url => ({url})),
    ...["attachment; filename=font.EOT", "attachment; filename*=UTF-8''test.svgz", "inline", "attachment; filename=../x", "attachment; filename=setup.xpi",
        'attachment; filename="a\\b.zip"', "attachment; filename=a; filename=b",
        "attachment; filename*=UTF-8''%00evil", "attachment; filename*=latin-1''binary",
        "attachment; filename=" + "游".repeat(86), "attachment; filename=abc\u202eabc"]
      .map(value => ({responseHeaders: [header(value)]})),
    ...["text/html", "text/javascript", "application/xhtml+xml", "image/png",
        "application/pdf", "font/woff2", "application/x-xpinstall", "application/json"]
      .map(value => ({responseHeaders: [header("attachment"), header(value, "Content-Type")]})),
    {responseHeaders: []}, {responseHeaders: [header("attachment"), header("inline")]},
  ];
  for (const [i, d] of skips.entries()) {
    const data = {requestId: String(i), ...d};
    f.begin(data);
    const result = f.headers(data);
    await tick();
    assert.equal(f.messages.length, 1, JSON.stringify(d));
    assert.ok(!(await result)?.cancel);
  }
});

test("a missing pause module, revoked host, inactive manager or incompatible core passes through", async () => {
  for (const options of [{pause: false}, {origins: []}, {allowed: false}, {closed: true}, {old: true}]) {
    const f = await fixture(options);
    if (options.old) f.send({type: "welcome", version: 2, generation: randomUUID()});
    else await f.welcome({ready: !options.closed});
    f.begin();
    if (options.old) assert.ok(f.port.closed);
    const result = f.headers();
    await tick();
    if (options.old && f.ports.length > 1) f.send({type: "welcome", version: 2, generation: randomUUID()});
    assert.ok(!(await result)?.cancel);
    assert.ok(f.ports.every(p => p.messages.length === 1));
    await f.click();
    assert.equal(f.offers.length, 1);
  }
});

test("expired, mismatched and denied reservations cannot cancel Firefox", async () => {
  for (const op of ["late", "deny", "expired", "lease", "offline", "site", "close", "permission"]) {
    const f = await ready();
    const {decision, reserve} = await held(f);
    f.reply("reserved", {generation: randomUUID()});
    f.reply("reserved", {request: randomUUID()});
    assert.equal(f.messages.length, 2);
    if (op === "late") await f.run(500);
    if (op === "expired") f.advance(501);
    if (op === "lease") await f.configure({lease: randomUUID()});
    if (op === "offline") f.port.onDisconnect.emit();
    if (op === "site") f.browser.tabs.get = async () => ({...tab, url: "https://other.invalid/"});
    if (op === "close") f.browser.tabs.onRemoved.emit(tab.id);
    if (op === "permission") f.browser.permissions.onRemoved.emit({origins: [site]});
    f.reply("reserved", {ok: op !== "deny"});
    assert.ok(!(await decision)?.cancel, op);
    assert.equal(f.messagesOf("commit").length, 0);
    if (op !== "offline") assert.equal(f.messagesOf("abort")[0]?.request, reserve.request, op);
    assert.equal(f.stored.handoff, undefined);
  }
});

test("a pause and immediate resume invalidate the original request", async () => {
  const f = await ready();
  const {decision} = await held(f);
  for (const paused of [true, false]) await f.panel({type: "pause", paused});
  f.reply("reserved");
  assert.ok(!(await decision)?.cancel);
  assert.equal(f.messagesOf("abort").length, 1);
  await f.panel({type: "pause", paused: true});
  f.begin({requestId: "second"});
  assert.ok(!(await f.headers({requestId: "second"}))?.cancel);
  assert.equal(f.messagesOf("reserve").length, 1);
  await f.click();
  assert.equal(f.offers.length, 1);
});

test("a return value, generic error, tab close or already-started body does not confirm ownership", async () => {
  for (const op of ["timeout", "close", "different", "tab", "started", "complete", "late"]) {
    const f = await ready();
    await arm(f);
    if (op === "timeout") await f.run(1500);
    if (op === "close") f.error({error: "NS_BINDING_ABORTED"});
    if (op === "different") f.error({url: url + "/other"});
    if (op === "tab") f.error({tabId: tab.id + 1});
    if (op === "started") f.webRequest.onResponseStarted.emit(request());
    if (op === "complete") f.webRequest.onCompleted.emit(request());
    if (op === "late") await f.configure({ready: false});
    f.error();
    await tick();
    assert.equal(f.messagesOf("abort").length, 1, op);
    assert.equal(f.messagesOf("commit").length, 0);
  }
});

test("one concurrent reservation, distinct IDs even for identical URLs", async () => {
  const f = await ready();
  const {decision} = await held(f);
  f.begin({requestId: "second"});
  assert.ok(!(await f.headers({requestId: "second"}))?.cancel);
  f.error({requestId: "second"});
  f.reply("reserved");
  assert.equal((await decision).cancel, true);
  f.error();
  await tick();
  assert.equal(f.messagesOf("reserve").length, 1);
  assert.equal(f.messagesOf("commit").length, 1);
});

test("lost response reconciles a persisted ID without replaying navigation or commit", async () => {
  const f = await ready();
  const r = await arm(f);
  f.error();
  await tick();
  f.port.onDisconnect.emit();
  await tick();
  assert.equal(f.stored.handoff, r.request);
  const next = await ready({stored: f.stored});
  assert.deepEqual(next.messages[1], {type: "query", request: r.request, generation: next.generation});
  next.send({type: "committed", request: r.request, ok: true, status: "queued"});
  await tick();
  assert.equal(next.stored.handoff, undefined);
  assert.equal(next.messages.length, 2);
});

test("upgrade revokes old menu grants but preserves the profile and resolves old receipts", async () => {
  const profile = randomUUID(), handoff = randomUUID();
  for (const captureVersion of [undefined, 3]) {
    const f = await ready({stored: {captureVersion, profile, handoff,
      epoch: randomUUID(), downloads: true, admitted: [1]}});
    assert.equal(f.messages[0].profile, profile);
    assert.equal(f.messages[1].request, handoff);
    f.send({type: "committed", request: handoff, status: "queued", ok: true});
    await tick();
    assert.deepEqual(f.stored, {profile, captureVersion: 3});
    assert.equal((await f.browser.permissions.getAll()).origins.length, 0);
    f.begin();
    assert.ok(!(await f.headers())?.cancel);
  }
});

test("a redirect from a sensitive link is not a new public request", async () => {
  const f = await ready();
  const unsafe = request({url: url + "?signature=private"});
  f.begin(unsafe);
  f.webRequest.onBeforeRedirect.emit({...unsafe, redirectUrl: url});
  f.begin();
  assert.equal(f.headers(), undefined);
  assert.equal(f.messages.length, 1);
});

test("revocation resolves the blocking listener during a frozen receipt write", async () => {
  const f = await ready();
  const {decision} = await held(f);
  let finish;
  f.browser.storage.local.set = () => new Promise(resolve => { finish = resolve; });
  f.reply("reserved");
  await tick();
  let settled = false;
  decision.then(answer => { settled = !answer?.cancel; });
  f.browser.permissions.onRemoved.emit({origins: [site]});
  await tick();
  assert.ok(settled);
  finish();
  await tick();
  assert.equal(f.messagesOf("abort").length, 1);
});

test("unrelated permission edits do not abandon an already cancelled attachment", async () => {
  const f = await ready();
  await arm(f);
  f.browser.permissions.onRemoved.emit({origins: ["https://other.invalid/*"]});
  f.browser.permissions.onAdded.emit({origins: ["https://new.invalid/*"]});
  f.error();
  await tick();
  assert.equal(f.messagesOf("commit").length, 1);
  f.reply("committed", {status: "queued"});
});

test("slow or failed receipt storage leaves the download with Firefox", async () => {
  for (const late of [false, true]) {
    const f = await ready();
    const {decision} = await held(f);
    let finish;
    const store = f.browser.storage.local.set;
    f.browser.storage.local.set = async data => {
      if (!late) throw Error("full");
      await new Promise(resolve => { finish = resolve; });
      return store(data);
    };
    f.reply("reserved");
    await tick();
    if (late) {
      await f.run(500);
      finish();
    }
    assert.ok(!(await decision)?.cancel);
    await tick();
    assert.equal(f.stored.handoff, undefined);
    assert.equal(f.messagesOf("abort").length, 1);
  }
});

test("a missing reply triggers a single query without a second commit", async () => {
  const f = await ready();
  const r = await arm(f);
  f.error();
  await f.run(4000);
  assert.equal(f.messagesOf("query")[0].request, r.request);
  assert.equal(f.messagesOf("commit").length, 1);
  f.reply("committed", {status: "unknown", ok: false});
  await tick();
  assert.equal((await f.panel({type: "status"})).query, true);
  assert.equal(f.stored.handoff, r.request);
  await f.panel({type: "dismiss"});
  assert.equal(f.stored.handoff, undefined);
});

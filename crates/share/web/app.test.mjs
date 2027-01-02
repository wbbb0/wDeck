import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import vm from "node:vm";
import { webcrypto } from "node:crypto";
import test from "node:test";

class Element {
  constructor(tag = "div") { this.tagName = tag; this.children = []; this.listeners = new Map(); this.dataset = {}; this.classList = { add() {}, remove() {} }; }
  append(...nodes) { this.children.push(...nodes); }
  replaceChildren(...nodes) { this.children = nodes; }
  addEventListener(event, callback) { this.listeners.set(event, callback); }
  removeEventListener(event) { this.listeners.delete(event); }
  setAttribute(key, value) { this[key] = value; }
  removeAttribute(key) { delete this[key]; }
  querySelector() { return null; }
  remove() {}
  click() { this.listeners.get("click")?.(); }
  focus() {}
  select() {}
}
const source = readFileSync(new URL("./app.js", import.meta.url), "utf8");
function harness(handler, put = async () => ({ state: "ready", received: 1, completed: 1 }), media = async () => ({ ok: true, status: 200, blob: async () => ({}) }), prefix = "") {
  const nodes = new Map(), calls = [], revoked = [], lifecycle = new Map(), xhrs = []; let active = 0, peak = 0, sends = 0, urlSerial = 0;
  class Xhr extends Element {
    constructor() { super(); this.upload = new Element(); xhrs.push(this); }
    open(method, url) { this.url = url; }
    setRequestHeader() {}
    async send(file) {
      active++; peak = Math.max(peak, active); sends++;
      this.upload.listeners.get("progress")?.({ loaded: file.size });
      try {
        const result = await put(this.url, file);
        if (result === "lost") { this.listeners.get("error")?.(); return; }
        this.status = 200; this.responseText = JSON.stringify(result); this.listeners.get("load")?.();
      } finally { active--; }
    }
    abort() { this.listeners.get("abort")?.(); }
  }
  const context = vm.createContext({
    document: { currentScript: { getAttribute: () => prefix + "app.js" }, getElementById(id) { if (!nodes.has(id)) nodes.set(id, new Element()); return nodes.get(id); },
      createElement: tag => new Element(tag), body: new Element(), addEventListener() {} },
    addEventListener: (event, callback) => lifecycle.set(event, callback),
    crypto: webcrypto, AbortController, DOMException, XMLHttpRequest: Xhr,
    URL: { createObjectURL: () => `blob:${++urlSerial}`, revokeObjectURL: url => revoked.push(url) },
    setTimeout: (callback, ms) => ms >= 30000 ? null : setTimeout(callback, 0), clearTimeout,
    fetch: async (url, options) => {
      if (url !== prefix + "api") return media(url, options);
      const payload = JSON.parse(options.body); calls.push(payload);
      const answer = await handler(payload, options);
      const code = answer?.http || 200;
      return { ok: code >= 200 && code < 300, status: code, json: async () => answer, body: { cancel: async () => {} } };
    },
  });
  vm.runInContext(source.replace('  renderQueue(); load("root");',
    '  globalThis.web = {state,api,uuid,endpoint,stripOuter,processJob,cancelJob,runQueue,renderQueue,enqueue,render,renderItems,renderSelection,load,dropped,thumbnail,thumbnailScope,thumbnails,chooseReplacement,replacementEntries};'), context);
  return { ...context.web, nodes, calls, revoked, lifecycle, xhrs, stats: () => ({ active, peak, sends }) };
}
test("a bookmarked root keeps its original round until a full reload", async () => {
  const h = harness(async () => ({http:410}), undefined, undefined, "/round1/");
  for (const kind of ["file", "zip", "put", "preview", "thumb"]) {
    assert.equal(h.endpoint(kind, "item"), "/round1/" + kind + "/item");
  }
  await assert.rejects(h.api({op:"finish"}, undefined, true), /共享已结束/);
  h.lifecycle.get("pageshow")({persisted:true});
  await assert.rejects(h.api({op:"begin"}), /共享已结束/);
  assert.equal(h.calls.length, 1);
  assert.ok(h.state.closed);
});

function job(files) {
  return { name: "Folder", directory: true, files, bytes: files.reduce((n, f) => n + f.size, 0),
    parent: "inbox1", parentName: "导入区", request: "request1", group: null, manifestOffset: 0,
    state: "queued", received: 0, completed: 0, sent: new Map(), controller: null, cancelRequested: false };
}
const file = (index, size = 10) => ({ path: `file${index}`, size, file: { name: `file${index}`, size } });

test("manifest pages are bounded; two PUTs maximum; finish waits for publishing", async () => {
  let statusCalls = 0, received = 0, completed = 0;
  const h = harness(async request => {
    if (request.op === "begin") return { group: "group1" };
    if (request.op === "status") return { state: statusCalls++ ? "done" : "listing", received, completed };
    if (request.op === "manifest") return {};
    if (request.op === "seal") return { state: "ready", received, completed };
    if (request.op === "slot") return { ticket: `ticket${request.index}` };
    if (request.op === "finish") return { state: "publishing", received, completed };
    throw Error(request.op);
  }, async (_url, data) => {
    await new Promise(resolve => setTimeout(resolve, 1)); received += data.size; completed++;
    return { state: "ready", received, completed };
  });
  const files = Array.from({ length: 130 }, (_, i) => file(i)); files[0] = file(0, 0);
  files.splice(40, 0, { path: "empty", size: 0, directory: true });
  const current = job(files); await h.processJob(current);
  assert.equal(current.state, "done"); assert.equal(h.stats().peak, 2); assert.equal(h.stats().sends, 130);
  assert.deepEqual(h.calls.filter(c => c.op === "manifest").map(c => c.files.length), [64,64,3]);
  assert.deepEqual(h.calls.filter(c => c.op === "manifest").map(c => c.offset), [0,64,128]);
  assert.equal(h.calls.filter(c => c.op === "finish").length, 1); assert.equal(statusCalls, 2);
});

test("lost accepted PUT response is queried without resending", async () => {
  let slots = 0;
  const h = harness(async request => {
    if (request.op === "begin") return { group: "g" };
    if (request.op === "status") return { state: "listing" };
    if (request.op === "manifest") return {};
    if (request.op === "seal") return { state: "ready" };
    if (request.op === "slot") return slots++ ? { done: true } : { ticket: "t" };
    if (request.op === "finish") return { state: "done", received: 10, completed: 1 };
  }, async () => "lost");
  const current = job([file(0)]); await h.processJob(current);
  assert.equal(current.state, "done"); assert.equal(h.stats().sends, 1); assert.equal(slots, 2);
});

test("unconfirmed failed body requires user retry and does not finish", async () => {
  const h = harness(async request => {
    if (request.op === "begin") return { group: "g" };
    if (request.op === "status") return { state: "listing" };
    if (request.op === "manifest") return {};
    if (request.op === "seal") return { state: "ready" };
    if (request.op === "slot") return { ticket: "t" };
  }, async () => "lost");
  await assert.rejects(h.processJob(job([file(0)])));
  assert.equal(h.stats().sends, 1); assert.equal(h.calls.some(c => c.op === "finish"), false);
});

test("lost begin is reconciled with the same request before cancelling", async () => {
  const h = harness(async request => request.op === "begin" ? { group: "existing" } : { state: "done", received: 10, completed: 1 });
  const current = job([file(0)]); current.beginSent = true; await h.cancelJob(current);
  assert.equal(h.calls[0].request, current.request); assert.equal(h.calls[1].group, "existing");
  assert.equal(current.state, "done"); assert.equal(current.files.length, 0);
  assert.match(current.note, /保留/);
});

test("queued cancellation does not allocate a server group", async () => {
  const h = harness(async () => { throw Error("unexpected request"); });
  const current = job([file(0)]); await h.cancelJob(current);
  assert.equal(current.state, "cancelled"); assert.equal(h.calls.length, 0);
});

test("429 waits before admitting a body and retry budget is finite", async () => {
  let count = 0;
  const h = harness(async () => ++count < 3 ? { http: 429 } : { ticket: "ok" });
  assert.equal((await h.api({ op: "slot" }, undefined, true)).ticket, "ok"); assert.equal(count, 3);
  const busy = harness(async () => ({ http: 429, error: "busy" }));
  await assert.rejects(busy.api({ op: "slot" }, undefined, true), /busy/); assert.equal(busy.calls.length, 13);
});

test("root permissions expose no upload; render caps DOM rows; names stay text", () => {
  const h = harness(async () => ({}));
  h.state.listing = { id: "root", name: "<script>literal</script>", area: "root", actions: [], items: Array.from({ length: 500 }, (_, i) => ({ id: `i${i}`, name: `name${i}`, kind: "file", actions: [] })) };
  h.render(); assert.equal(h.nodes.get("directory-actions").children.length, 0);
  assert.equal(h.nodes.get("items").children.length, 120); assert.equal(h.nodes.get("title").textContent, "<script>literal</script>");
  assert.throws(() => h.endpoint("file", "../escape")); assert.match(h.uuid(), /^[a-f0-9-]{36}$/);
});

test("cancelled media selection does not filter the next volume bundle", async () => {
  const h = harness(async () => ({}));
  const choose = async (area, index) => {
    h.state.listing = { id: area, name: area, area, actions: ["upload"], items: [] };
    h.render();
    h.nodes.get("directory-actions").children[index].click();
    await Promise.resolve();
    return h.nodes.get("file-input");
  };
  assert.match((await choose("media", 0)).accept, /image/);
  assert.equal((await choose("inbox", 2)).accept, "");
  assert.equal(h.nodes.get("file-input").dataset.bundle, "true");
  assert.equal((await choose("inbox", 0)).dataset.bundle, undefined);
});

test("folder root is removed but empty subdirectories survive", () => {
  const h = harness(async () => ({}));
  const group = h.stripOuter([{ path: "Game", size: 0, directory: true }, { path: "Game/empty", size: 0, directory: true }, { ...file(0), path: "Game/bin/file0" }]);
  assert.equal(group.name, "Game"); assert.deepEqual(Array.from(group.files, f => f.path), ["empty", "bin/file0"]);
});

test("server cursor navigation preserves selections and original upload target", async () => {
  const h = harness(async request => ({ id: request.id, name: "Directory", area: "inbox", actions: ["upload"], items: [] }));
  h.state.trail = [{ id: "root", name: "root" }, { id: "directory", name: "Directory" }];
  h.state.selected.set("selected", { id: "selected" });
  const current = job([file(0)]); h.state.jobs.push(current);
  await h.load("directory", { page: 1, cursor: "cursor1" });
  assert.equal(h.state.selected.size, 1); assert.equal(current.parent, "inbox1");
  await h.load("other"); assert.equal(h.state.selected.size, 0); assert.equal(current.parent, "inbox1");
});


test("thumbnail reads use two slots, retry 429, and revoke old-page blobs", async () => {
  let active = 0, peak = 0, busy = true;
  const h = harness(async () => ({}), undefined, async (url, options) => {
    active++; peak = Math.max(peak, active);
    await new Promise(resolve => setTimeout(resolve, 2)); active--;
    assert.equal(options.cache, "no-store");
    if (url === "thumb/i0" && busy) { busy = false; return { status: 429, body: { cancel: async () => {} } }; }
    return { status: 200, ok: true, blob: async () => ({}) };
  });
  const images = Array.from({ length: 7 }, () => new Element("img"));
  images.forEach((image, index) => h.thumbnail(image, `i${index}`));
  for (let tries = 0; tries < 100 && images.some(image => !image.src); tries++) await new Promise(resolve => setTimeout(resolve, 3));
  assert.equal(peak, 2); assert.equal(busy, false); assert.ok(images.every(image => image.src));
  h.thumbnailScope(["i6"]); assert.equal(h.thumbnails.size, 1); assert.equal(h.revoked.length, 6);
  h.thumbnailScope([]); assert.equal(h.revoked.length, 7);
});

test("save replacement validates 64 existing targets before opening picker or submission", () => {
  const h = harness(() => { throw Error("no request expected"); });
  const items = Array.from({length:65}, (_, i) => ({id:`save${i}`,name:`slot${i}.sav`,kind:"file",actions:["replace"]}));
  assert.throws(() => h.chooseReplacement(items, "saves"), /64/);
  assert.equal(h.state.replacement, null);
  const selected = items.slice(0,64), files = selected.map(item => ({name:item.name,size:7}));
  const entries = h.replacementEntries(files, selected);
  assert.equal(entries.length,64);
  assert.equal(entries[63].target,"save63");
  assert.equal(entries[63].path,"slot63.sav");
  assert.throws(() => h.replacementEntries(files.slice(1), selected), /数量/);
  assert.throws(() => h.replacementEntries([{name:"new.sav",size:1},files[1]], selected.slice(0,2)), /文件名/);
  assert.throws(() => h.replacementEntries([files[0]], [{...items[0],actions:["download"]}]), /已有文件/);
  assert.throws(() => h.replacementEntries([files[0]], [{...items[0],kind:"dir"}]), /已有文件/);
  assert.equal(h.calls.length,0);
});

const cards = h => h.nodes.get("queue-list").children.filter(row => row.tagName === "article");
const tick = () => new Promise(resolve => setTimeout(resolve, 0));
const command = (row, name) => row.children.at(-1).children.find(control => control.textContent === name);
function deferred() {
  let resolve, reject;
  const promise = new Promise((done, fail) => { resolve = done; reject = fail; });
  return { promise, resolve, reject };
}
const record = (i, state) => ({ ...job([file(i)]), request: "req" + i, name: "job" + i, state });

test("cancel and finish preserve authoritative failure, even when publication is uncertain", async () => {
  for (const message of ["发布结果待核对，请刷新目录", "目标已变化"]) {
    const h = harness(async () => ({ state: "failed", message }));
    const current = record(1, "interrupted"); current.group = "g"; h.state.jobs = [current];
    await h.cancelJob(current);
    assert.equal(current.state, "failed"); assert.equal(current.note, message);
    assert.equal(current.files.length, 0);
    await h.cancelJob(current);
    assert.equal(h.calls.length, 1);
    h.nodes.get("clear-complete").click();
    assert.equal(h.state.jobs[0], current);
    const another = record(2, "queued"); another.group = "g2";
    h.state.jobs.push(another); await h.runQueue();
    assert.equal(another.state, "failed"); assert.equal(another.note, message);
    assert.equal(another.files.length, 0);
  }
});

test("the active upload stays operable beyond 24 interrupted groups, without changing FIFO", () => {
  const h = harness(() => { throw Error("unexpected request"); });
  for (const count of [0, 1, 24, 25, 2048]) {
    const jobs = Array.from({length: count}, (_, i) => record(i + 1, i === count - 1 ? "uploading" : "interrupted"));
    const order = jobs.slice();
    h.state.jobs = jobs; h.renderQueue();
    assert.equal(h.nodes.get("queue-count").textContent, String(count));
    assert.equal(cards(h).length, Math.min(count, 24));
    if (!count) continue;
    assert.equal(cards(h)[0].children[0].textContent, "job" + count);
    const seen = new Set();
    for (let page = 0; page < 90; page++) {
      assert.ok(cards(h).length <= 24);
      assert.equal(cards(h)[0].children[0].textContent, "job" + count);
      for (const row of cards(h)) seen.add(row.children[0].textContent);
      if (h.nodes.get("queue-next").disabled) break;
      h.nodes.get("queue-next").click();
      assert.ok(seen.size <= count);
    }
    assert.equal(seen.size, count);
    assert.deepEqual(h.state.jobs, order);
    h.state.jobs = [jobs[0]]; h.renderQueue();
    assert.equal(h.nodes.get("queue-previous").disabled, true);
  }
});

test("a lost cancel can only query its original group, even across a publishing response", async () => {
  let queries = 0;
  const h = harness(async r => {
    assert.equal(r.group, "original");
    if (r.op === "cancel" || ++queries === 1) throw Error("connection lost");
    assert.equal(r.op, "status");
    return { state: queries === 2 ? "publishing" : "done" };
  });
  const task = record(1, "interrupted"); task.group = "original"; task.restore = true;
  h.state.jobs = [task];
  await Promise.all([h.cancelJob(task), h.cancelJob(task)]);
  assert.equal(task.state, "interrupted");
  assert.equal(task.files.length, 0);
  assert.equal(command(cards(h)[0], "取消"), undefined);
  command(cards(h)[0], "查询结果").click();
  for (let i = 0; i < 20 && task.state !== "done"; i++) await tick();
  assert.equal(task.state, "done");
  assert.match(task.note, /待恢复.*掌机确认/);
  assert.deepEqual(h.calls.map(r => r.op), ["cancel", "status", "status", "status"]);
  assert.equal(h.stats().sends, 0);
});

test("finish retry with an uncertain reply skips all slots and bodies", async () => {
  let finishes = 0;
  const h = harness(async r => {
    if (r.op === "status") return { state: "ready" };
    if (r.op === "slot") return { ticket: "t" };
    if (r.op === "finish") {
      if (!finishes++) throw Error("lost finish");
      return { state: "done" };
    }
    throw Error(r.op);
  });
  const task = record(1, "queued"); task.group = "g"; h.state.jobs = [task];
  await h.runQueue();
  assert.equal(task.state, "interrupted"); assert.equal(task.files.length, 0);
  command(cards(h)[0], "查询结果").click();
  for (let i = 0; i < 20 && task.state !== "done"; i++) await tick();
  assert.equal(task.state, "done"); assert.equal(h.stats().sends, 1);
  assert.deepEqual(h.calls.map(r => r.op), ["status", "slot", "finish", "status", "status", "finish"]);
});

test("late begin and finally cannot overwrite the current cancel attempt or its request", async () => {
  const lost = deferred(), cancel = deferred();
  let begins = 0;
  const h = harness(async r => {
    if (r.op === "begin") return ++begins === 1 ? lost.promise : { group: "existing" };
    if (r.op === "cancel") return cancel.promise;
    throw Error(r.op);
  });
  const task = record(1, "queued"); h.state.jobs = [task];
  const running = h.runQueue(); await tick();
  const stopping = h.cancelJob(task); await tick();
  assert.deepEqual(h.calls[0], h.calls[1]); assert.equal(h.calls[2].group, "existing");
  const current = task.controller;
  lost.resolve({ group: "late" }); await running;
  assert.ok(current && task.controller === current); assert.equal(task.group, "existing");
  cancel.resolve({ state: "failed", message: "请核对目录" }); await stopping;
  assert.equal(task.state, "failed"); assert.equal(task.note, "请核对目录");
  assert.equal(task.controller, null); assert.equal(task.files.length, 0);
});

test("pagehide stops the queue; a stale PUT cannot corrupt a retry or its progress", async () => {
  const old = deferred(), next = deferred();
  let puts = 0;
  const h = harness(async r => {
    if (r.op === "status") return { state: "ready" };
    if (r.op === "slot") return { ticket: "t" };
    if (r.op === "finish") return { state: "done" };
    throw Error(r.op);
  }, async () => ++puts === 1 ? old.promise : next.promise);
  const task = record(1, "queued"); task.group = "original"; h.state.jobs = [task];
  const running = h.runQueue(); await tick();
  const lateProgress = h.xhrs[0].upload.listeners.get("progress");
  h.lifecycle.get("pagehide")(); await running;
  assert.equal(h.xhrs[0].upload.listeners.has("progress"), false);
  assert.equal(task.state, "interrupted"); assert.equal(task.sent.size, 0);
  h.lifecycle.get("pageshow")({ persisted: true });
  assert.equal(puts, 1);
  command(cards(h)[0], "重试 / 查询").click(); await tick();
  assert.equal(puts, 2);
  const controller = task.controller;
  lateProgress({ loaded: 1 });
  old.resolve({ state: "failed" }); await tick();
  assert.ok(controller && task.controller === controller);
  assert.equal(task.state, "uploading"); assert.equal(task.sent.get(0), 10);
  next.resolve({ state: "ready", received: 10, completed: 1 }); await tick();
  assert.equal(task.state, "done"); assert.equal(task.sent.size, 0);
  assert.equal(task.files.length, 0);
});

test("failure records survive history trimming, remain reachable, and never send a cancellation on removal", async () => {
  const h = harness(async r => r.op === "begin" ? { group: "g" } : { state: "done" });
  h.state.jobs = Array.from({length: 25}, (_, i) => record(i, "failed"));
  const failed = h.state.jobs[24];
  h.state.jobs.push(...Array.from({length: 10}, (_, i) => record(i + 25, "queued")));
  await h.runQueue();
  assert.equal(h.state.jobs.filter(j => j.state === "done").length, 8);
  h.nodes.get("clear-complete").click();
  assert.equal(h.state.jobs.length, 25);
  h.nodes.get("queue-next").click();
  assert.equal(cards(h)[0].children[0].textContent, failed.name);
  command(cards(h)[0], "移除记录").click(); await tick();
  assert.equal(h.state.jobs.length, 24); assert.equal(h.state.queuePage, 0);
  assert.equal(h.calls.some(r => r.op === "cancel"), false);
  h.state.jobs = Array.from({length: 2048}, (_, i) => record(i, "failed"));
  assert.throws(() => h.enqueue([record(2049, "queued")], {id:"inbox"}), /移除/);
  assert.equal(h.state.jobs.length, 2048); assert.equal(h.nodes.get("transfers").hidden, false);
});

test("losing a PUT and its slot query retries discovery, never the accepted file", async () => {
  let slots = 0;
  const h = harness(async r => {
    if (r.op === "status") return { state: "ready" };
    if (r.op === "slot") {
      if (++slots === 2) throw Error("query lost");
      return slots === 1 ? { ticket: "t" } : { done: true };
    }
    if (r.op === "finish") return { state: "failed", message: "publication error" };
    throw Error(r.op);
  }, async () => "lost");
  const task = record(1, "queued"); task.group = "group"; h.state.jobs = [task];
  await h.runQueue();
  assert.equal(task.state, "interrupted"); assert.equal(task.files.length, 1);
  command(cards(h)[0], "重试 / 查询").click(); await tick();
  assert.equal(task.state, "failed"); assert.equal(task.note, "publication error");
  assert.equal(task.files.length, 0); assert.equal(h.stats().sends, 1);
  assert.equal(command(cards(h)[0], "取消"), undefined);
  assert.equal(command(cards(h)[0], "重试 / 查询"), undefined);
});

test("removing an interrupted record releases the file budget without a request", async () => {
  const h = harness(async () => { throw Error("unexpected request"); });
  const task = record(1, "interrupted"); task.group = "g"; task.files.length = 150000;
  h.state.jobs = [task]; h.renderQueue();
  assert.throws(() => h.enqueue([record(2, "queued")], {id:"inbox"}), /队列已满/);
  command(cards(h)[0], "移除记录").click(); await tick();
  assert.equal(h.state.jobs.length, 0); assert.equal(task.files.length, 0);
  assert.equal(h.calls.length, 0);
});

test("a rejected manifest settles from its receipt even when the next status query would be lost", async () => {
  for (const [http, message] of [[400, "请求无效"], [409, "清单中的文件名或目录重复"], [429, "传输繁忙"]]) {
    let queried = false;
    const h = harness(async request => {
      if (request.op === "status" && !queried) { queried = true; return { state: "listing" }; }
      if (request.op === "manifest") return { http, error: message, receipt: { state: "failed", message } };
      throw Error("status unavailable");
    });
    const task = record(1, "queued"); task.group = "g"; h.state.jobs = [task];
    await h.runQueue();
    assert.equal(task.state, "failed");
    assert.equal(task.note, message);
    assert.equal(task.files.length, 0);
    assert.equal(command(cards(h)[0], "重试 / 查询"), undefined);
    assert.deepEqual(h.calls.map(r => r.op), ["status", "manifest"]);
  }
});

test("HTTP errors without a manifest receipt cannot decide the group result", async () => {
  for (const http of [400, 409]) {
    let queried = false;
    const h = harness(async request => {
      if (request.op === "manifest") return { http, error: "拒绝请求" };
      if (!queried) { queried = true; return { state: "listing" }; }
      throw Error("status unavailable");
    });
    const task = record(1, "queued"); task.group = "g"; h.state.jobs = [task];
    await h.runQueue();
    assert.equal(task.state, "interrupted");
    assert.equal(task.files.length, 1);
    assert.deepEqual(h.calls.map(r => r.op), ["status", "manifest", "status"]);
  }
});

test("a definitive rejection on the original begin settles a lost registration even during cancellation", async () => {
  let begins = 0;
  const h = harness(async request => {
    assert.equal(request.op, "begin");
    if (!begins++) throw Error("reply lost");
    return { http: 409, error: "不支持此格式" };
  });
  const task = record(1, "queued"); h.state.jobs = [task];
  await h.runQueue(); assert.equal(task.state, "interrupted");
  await h.cancelJob(task); await h.cancelJob(task);
  assert.equal(task.state, "failed"); assert.equal(task.note, "不支持此格式");
  assert.equal(task.files.length, 0); assert.equal(h.calls.length, 2);
  assert.deepEqual(h.calls[0], h.calls[1]);
  assert.equal(command(cards(h)[0], "查询结果"), undefined);
});

test("background completion never aborts an in-flight view-target navigation", async () => {
  const view = deferred(), receipt = deferred();
  let signal;
  const h = harness(async (request, options) => {
    if (request.op === "status") return receipt.promise;
    if (request.id === "media") { signal = options.signal; return view.promise; }
    return { id: request.id, area: "inbox", name: "导入区", actions: [], items: [] };
  });
  await h.load("inbox1");
  const failed = record(1, "failed"), done = record(2, "queued");
  failed.parent = "media"; done.group = "g"; h.state.jobs = [failed, done];
  const running = h.runQueue();
  command(cards(h)[1], "查看目标").click(); await tick();
  receipt.resolve({ state: "done" }); await running;
  assert.equal(signal.aborted, false);
  view.resolve({ id: "media", name: "媒体", area: "media", actions: [], items: [] });
  await tick();
  assert.equal(h.state.listing.id, "media");
  assert.deepEqual(h.calls.filter(r => r.op === "list").map(r => r.id), ["inbox1", "media"]);
});

test("the original breadcrumb survives asynchronous folder enumeration and save selection", async () => {
  const trail = [{ id: "root", name: "文件" }, { id: "inbox", name: "导入区" }, { id: "nested", name: "目录" }];
  const h = harness(async r => {
    if (r.op === "begin") return { http: 409, error: "occupied" };
    return { id: r.id, area: "inbox", name: r.id, actions: ["upload"], items: [] };
  });
  await h.load("nested", {trail: trail.slice()});
  const batch = deferred();
  let first = true;
  const folder = { name: "tree", isDirectory: true, createReader: () => ({
    readEntries: resolve => {
      if (first) { first = false; batch.promise.then(resolve); } else resolve([]);
    },
  }) };
  const pending = h.dropped({items: [{webkitGetAsEntry: () => folder}]}, h.state.listing);
  await h.load("media", {trail: [trail[0], {id: "media", name: "媒体"}]});
  batch.resolve([]); await pending; await tick();
  command(cards(h)[0], "查看目标").click(); await tick();
  assert.deepEqual(Array.from(h.state.trail, entry => entry.id), ["root", "inbox", "nested"]);
  const items = [{ id: "slot", name: "one.sav", actions: ["replace"], kind:"file" }];
  await h.load("game", {trail: [trail[0], {id:"saves", name:"存档"}, {id:"game", name:"游戏"}]});
  h.chooseReplacement(items, "game");
  await h.load("root", {trail:[trail[0]]});
  const input = h.nodes.get("replacement-input");
  input.files = [file(1).file]; input.listeners.get("change")({target:input}); await tick();
  assert.deepEqual(Array.from(h.state.jobs.at(-1).trail, entry => entry.id), ["root", "saves", "game"]);
});

test("file and folder dialogs bind the upload target on open and clear it on cancel", async () => {
  const h = harness(async r => r.op === "begin" ? { http: 409, error: "occupied" } :
    { id: r.id, area: "inbox", name: r.id, actions: ["upload"], items: [] });
  const open = id => h.load(id, {trail:[{id:"root", name:"文件"}, {id, name:id}]});
  for (const [index, id] of [[0, "file-input"], [1, "folder-input"]]) {
    await open("original");
    h.nodes.get("directory-actions").children[index].click(); await tick();
    await open("later");
    const input = h.nodes.get(id);
    const change = async () => {
      input.files = [{ ...file(1).file, webkitRelativePath: "dir/file1" }];
      await input.listeners.get("change")({target: input}); await tick();
    };
    await change();
    assert.equal(h.state.jobs.at(-1).parent, "original");
    assert.deepEqual(Array.from(h.state.jobs.at(-1).trail, entry => entry.id), ["root", "original"]);
    h.nodes.get("directory-actions").children[index].click(); await tick();
    input.listeners.get("cancel")();
    await open("different"); await change();
    assert.equal(h.state.jobs.at(-1).parent, "different");
  }
});

test("completions during a list request coalesce into one refresh of its visible target", async () => {
  for (const start of ["inbox1", "media"]) {
    const pending = deferred(), list = (id, name) => ({ id, area: "inbox", name, actions: [], items: [] });
    let lists = 0;
    const h = harness(async r => {
      if (r.op === "status") return { state: "done" };
      if (++lists === 2) return pending.promise;
      return list(r.id, lists === 1 ? "original" : "updated");
    });
    await h.load(start);
    const loading = h.load("inbox1");
    h.state.jobs = Array.from({length: 25}, (_, i) => ({ ...record(i, "queued"), group: "g" + i }));
    await h.runQueue();
    assert.equal(lists, 2);
    pending.resolve(list("inbox1", "old snapshot")); await loading; await tick();
    assert.equal(lists, 3);
    assert.equal(h.state.listing.name, "updated");
    assert.equal(h.calls.filter(r => r.op === "status").length, 25);
  }
});

test("failed navigation refreshes a changed original directory, pagehide discards pending work", async () => {
  for (const closed of [false, true]) {
    const pending = deferred();
    let lists = 0;
    const h = harness(async r => {
      if (r.op === "status") return { state: "done" };
      if (++lists === 2) return pending.promise;
      return { id:r.id, area:"inbox", name:"inbox", actions:[], items:[] };
    });
    await h.load("inbox1");
    const loading = h.load("media");
    h.state.jobs = [{ ...record(1, "queued"), group: "g" }];
    await h.runQueue();
    if (closed) h.lifecycle.get("pagehide")();
    pending.reject(Error("navigation failed")); await loading; await tick();
    assert.equal(lists, closed ? 2 : 3);
    assert.equal(h.state.listing.id, "inbox1");
  }
});

test("superseded lists cannot steal or duplicate a pending refresh", async () => {
  for (const destination of ["inbox1", "other"]) {
    const stale = deferred(), next = deferred();
    let lists = 0;
    const listing = id => ({id, name:id, area:"inbox", actions:[], items:[]});
    const h = harness(async r => {
      if (r.op === "status") return { state: "done" };
      lists++;
      if (lists === 2) return stale.promise;
      if (lists === 3) return next.promise;
      return listing(r.id);
    });
    await h.load("inbox1");
    const old = h.load("media");
    h.state.jobs = [{ ...record(1, "queued"), group: "g" }];
    await h.runQueue();
    const newest = h.load(destination);
    stale.resolve(listing("media")); await old;
    assert.equal(lists, 3);
    assert.equal(h.state.listing.id, "inbox1");
    if (destination === "other") next.reject(Error("navigation failed"));
    else next.resolve(listing(destination));
    await newest; await tick();
    assert.equal(lists, destination === "other" ? 4 : 3);
    assert.equal(h.state.listing.id, "inbox1");
  }
});

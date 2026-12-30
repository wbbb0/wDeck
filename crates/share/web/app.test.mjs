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
function harness(handler, put = async () => ({ state: "ready", received: 1, completed: 1 }), media = async () => ({ ok: true, status: 200, blob: async () => ({}) })) {
  const nodes = new Map(), calls = [], revoked = []; let active = 0, peak = 0, sends = 0, urlSerial = 0;
  class Xhr extends Element {
    constructor() { super(); this.upload = new Element(); }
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
    document: { getElementById(id) { if (!nodes.has(id)) nodes.set(id, new Element()); return nodes.get(id); },
      createElement: tag => new Element(tag), body: new Element(), addEventListener() {} },
    crypto: webcrypto, AbortController, DOMException, XMLHttpRequest: Xhr,
    URL: { createObjectURL: () => `blob:${++urlSerial}`, revokeObjectURL: url => revoked.push(url) },
    setTimeout: (callback, ms) => ms >= 30000 ? null : setTimeout(callback, 0), clearTimeout,
    fetch: async (url, options) => {
      if (url !== "api") return media(url, options);
      const payload = JSON.parse(options.body); calls.push(payload);
      const answer = await handler(payload, options);
      const code = answer?.http || 200;
      return { ok: code >= 200 && code < 300, status: code, json: async () => answer, body: { cancel: async () => {} } };
    },
  });
  vm.runInContext(source.replace('  renderQueue(); load("root");',
    '  globalThis.web = {state,api,uuid,endpoint,stripOuter,processJob,cancelJob,render,renderItems,renderSelection,load,dropped,thumbnail,thumbnailScope,thumbnails,chooseReplacement,replacementEntries};'), context);
  return { ...context.web, nodes, calls, revoked, stats: () => ({ active, peak, sends }) };
}
function job(files) {
  return { name: "Folder", directory: true, files, bytes: files.reduce((n, f) => n + f.size, 0),
    parent: "inbox1", parentName: "导入区", request: "request1", group: null, manifestOffset: 0,
    state: "queued", received: 0, completed: 0, sent: new Map(), controller: null, cancelling: false };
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

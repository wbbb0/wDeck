import assert from "node:assert/strict";
import {readFileSync} from "node:fs";
import test from "node:test";
import vm from "node:vm";

const source = readFileSync(new URL("./app.js", import.meta.url), "utf8");
const base = "http://test.invalid/round/";
const connection = "18446744073709551615";
const flush = () => new Promise(resolve => setImmediate(resolve));

class Element {
  dataset = {};
  value = "";
  style = {};
  classList = {toggle() {}};
  listeners = {};
  captures = new Set();
  addEventListener(name, handler) { this.listeners[name] = handler; }
  getBoundingClientRect() { return {left: 20, top: 10}; }
  setPointerCapture(id) { this.captures.add(id); }
  hasPointerCapture(id) { return this.captures.has(id); }
  releasePointerCapture(id) {
    this.captures.delete(id);
    this.onlostpointercapture({pointerId: id});
  }
  blur() {}
}

async function remote({hidden = false, reason = "ready", join = 200} = {}) {
  const state = {reason, connection, epoch: "33", pointer: true, text: true, remainingMs: 0};
  const calls = [], timers = new Map(), frames = new Map();
  const elements = new Map();
  const el = key => {
    if (!elements.has(key)) elements.set(key, new Element());
    return elements.get(key);
  };
  const pads = ["move", "horizontal", "vertical", "left", "middle", "right"].map(kind => {
    el(kind).dataset.pad = kind;
    return el(kind);
  });
  const document = Object.assign(new Element(), {
    currentScript: {src: base + "app.js"}, querySelectorAll: () => pads, getElementById: el, hidden,
  });
  const window = new Element();
  let now = 0, serial = 0;
  const next = {join};
  const set = (map, data) => { map.set(++serial, data); return serial; };
  const context = vm.createContext({
    document, window, URL, TextEncoder, AbortController, performance: {now: () => now},
    requestAnimationFrame: callback => set(frames, callback), cancelAnimationFrame: id => frames.delete(id),
    setTimeout: (callback, delay) => set(timers, {callback, delay}), clearTimeout: id => timers.delete(id),
    fetch: async (url, options) => {
      assert.equal(options.method, "POST");
      assert.equal(options.credentials, "omit");
      assert.equal(options.redirect, "error");
      assert.equal(options.mode, "same-origin");
      assert.equal(url.href.slice(0, base.length), base);
      const path = url.href.slice(base.length);
      const body = JSON.parse(options.body);
      const kind = path.split("/")[0];
      if (kind === "input") assert.equal(path, "input/" + body.connection);
      calls.push({kind, ...body});
      const reply = await next[kind];
      const status = typeof reply === "number" ? reply : 200;
      return {status, ok: status === 200, json: async () =>
        ({...state, seq: body.seq, outcome: "sent", ...reply})};
    },
  });
  vm.runInContext(source, context);
  await flush();
  const input = () => calls.filter(e => e.kind === "input");
  const actions = () => input().flatMap(e => e.actions);
  const frame = async (elapsed = 17) => {
    now += elapsed;
    for (const [id, run] of [...frames]) { frames.delete(id); run(); }
    await flush();
  };
  const ping = async delay => {
    const [id, job] = [...timers].find(([, x]) => x.delay === delay);
    timers.delete(id);
    await job.callback();
    await flush();
  };
  function point(kind, event, id, x = 0, y = 0) {
    el(kind)["onpointer" + event]({pointerId: id, clientX: x, clientY: y, button: 0, preventDefault() {}});
  }
  const draft = el("draft");
  function type(text) {
    draft.value = text;
    draft.selectionStart = draft.selectionEnd = text.length;
    draft.oninput();
  }
  function visibility(hidden) {
    document.hidden = hidden;
    document.listeners.visibilitychange();
  }
  return {el, window, point, state, next, input, actions, frame, ping, draft, type, visibility, calls, timers,
    send: () => el("send").onclick()};
}

test("only a visible page joins, a conflict cannot take over, and an expired round never retries", async () => {
  const r = await remote({hidden: true, join: 409});
  assert.deepEqual(r.calls, []);
  r.visibility(false);
  await flush();
  assert.match(r.el("reason").textContent, /其他页面/);
  assert.equal(r.timers.size, 0);
  r.next.join = 200;
  await r.el("join").onclick();
  r.type("test");
  r.next.ping = 410;
  await r.ping(1000);
  assert.equal(r.draft.value, "");
  assert.equal(r.el("join").hidden, true);
  r.visibility(true);
  r.visibility(false);
  assert.deepEqual(r.calls.map(c => c.kind), ["join", "join", "ping", "leave"]);
});

test("composition, Enter and unmodified paste or drop never send; UTF-8 limit is exact", async () => {
  const r = await remote();
  const d = r.draft;
  d.listeners.compositionstart();
  r.type("pin");
  r.send();
  d.listeners.compositionend();
  d.onkeydown({key: "Enter", preventDefault() {}});
  for (const value of ["a\r\nb", "\t", "\u2029", "\0", "\u0085", "界".repeat(2731)]) {
    const source = {getData: () => value};
    for (const callback of [d.onpaste, d.ondrop, d.onbeforeinput]) {
      let rejected = false;
      callback({clipboardData: source, dataTransfer: source, data: value, preventDefault() { rejected = true; }});
      assert.ok(rejected);
    }
  }
  r.type("😀".repeat(2049));
  r.send();
  assert.deepEqual(r.input(), []);
  const value = " AbC" + "😀".repeat(2046) + "    ";
  r.type(value);
  r.send();
  r.send();
  await flush();
  assert.deepEqual(r.actions(), [{type: "text", text: value}]);
  assert.equal(d.value, "");
});

test("a text receipt applies only to the matching draft and connection, with no automatic resend", async () => {
  const r = await remote();
  let finish;
  r.next.input = new Promise(resolve => { finish = resolve; });
  r.type("old");
  r.send();
  r.type("new");
  r.send();
  finish({outcome: "sent"});
  await flush();
  assert.equal(r.draft.value, "new");
  for (const outcome of ["unknown", "partial", "rejected"]) {
    r.next.input = {outcome};
    r.send();
    await flush();
    await r.ping(1000);
    assert.equal(r.draft.value, "new");
    assert.match(r.el("feedback").textContent, /核对|未发送/);
  }
  assert.deepEqual(r.input().map(c => c.seq), [1, 2, 3, 4]);
  r.next.input = new Promise(resolve => { finish = resolve; });
  r.send();
  r.visibility(true);
  assert.equal(r.draft.value, "");
  r.state.connection = "233";
  r.visibility(false);
  await flush();
  r.type("another");
  finish({connection});
  await flush();
  assert.equal(r.draft.value, "another");
  assert.equal(r.input().length, 5);
});

test("click must finish before sending, and local priority keeps edits but drops contacts", async () => {
  const r = await remote();
  let finish;
  r.next.input = new Promise(resolve => { finish = resolve; });
  r.type(" A ");
  r.point("move", "down", 1);
  r.point("move", "up", 1);
  r.send();
  finish({text: false});
  await flush();
  r.send();
  assert.equal(r.actions().length, 1);
  r.next.input = {};
  await r.ping(1000);
  r.point("left", "down", 2);
  r.point("move", "down", 3);
  await flush();
  Object.assign(r.state, {epoch: "0", reason: "local", remainingMs: 2900});
  await r.ping(120);
  r.type("B");
  r.send();
  assert.ok(r.el("send").disabled);
  assert.equal(r.el("left").captures.size, 0);
  Object.assign(r.state, {epoch: "42", reason: "ready"});
  await r.ping(300);
  r.point("move", "move", 3, 50);
  r.point("left", "up", 2);
  await r.frame();
  assert.deepEqual(r.actions().map(x => x.type), ["click", "button"]);
  r.send();
  await flush();
  assert.equal(r.input()[2].epoch, "42");
  assert.deepEqual(r.actions()[2], {type: "text", text: "B"});
});

test("three independent buttons, drag and tap preserve edges and relative deltas", async () => {
  const r = await remote();
  for (const [i, name] of ["left", "middle", "right"].entries()) {
    r.point(name, "down", i);
    r.point("move", "down", 3);
    r.point("move", "move", 3, 3, 0);
    r.point("move", "move", 3, 13, -3);
    r.point("move", "up", 3, 30, -4);
    r.point(name, "up", i);
    await flush();
    assert.deepEqual(r.actions().slice(-3), [
      {type: "button", button: name, down: true},
      {type: "move", x: 30, y: -4},
      {type: "button", button: name, down: false},
    ]);
  }
  r.point("move", "down", 1);
  r.point("left", "down", 2);
  r.point("left", "up", 2);
  r.point("move", "up", 1);
  await flush();
  assert.ok(!r.actions().some(a => a.type === "click"));
  r.point("move", "down", 1);
  r.point("move", "up", 1, 2, 2);
  await flush();
  assert.deepEqual(r.actions().at(-1), {type: "click", button: "left"});
});

test("wheel direction changes preserve edges and leftovers never leak across gestures", async () => {
  const r = await remote();
  r.point("horizontal", "down", 5);
  r.point("horizontal", "move", 5, 26, 90);
  r.point("horizontal", "move", 5, 50, -90);
  r.point("horizontal", "up", 5, 37);
  r.point("vertical", "down", 6);
  r.point("vertical", "up", 6, 300, -12);
  r.point("vertical", "down", 7);
  r.point("vertical", "up", 7, 300, -2);
  r.point("vertical", "down", 8);
  r.point("vertical", "up", 8, -300, -13);
  await r.frame();
  assert.equal(r.input().length, 1);
  assert.deepEqual(r.actions(), [
    {type: "scroll", x: 3, y: 0}, {type: "scroll", x: -1, y: 0}, {type: "scroll", x: 0, y: -1},
  ]);
});

test("lost capture, cancellation, blur and stale movement flush unsent actions without replay", async () => {
  const r = await remote();
  r.point("right", "down", 1);
  r.point("move", "down", 2);
  r.point("move", "move", 2, 70, 20);
  r.el("right").releasePointerCapture(1);
  await r.frame();
  r.point("left", "down", 4);
  r.point("left", "cancel", 4);
  await flush();
  r.point("middle", "down", 5);
  r.window.listeners.blur();
  await flush();
  r.window.listeners.focus();
  r.point("move", "down", 6);
  r.point("move", "move", 6, 22);
  await r.frame(240);
  r.point("move", "up", 6);
  assert.deepEqual(r.input().map(c => c.seq), [1, 2, 3]);
  assert.equal(r.calls.filter(c => c.kind === "cancel").length, 4);
  assert.ok(r.actions().every(a => a.type === "button" && a.down));
  r.el("leave").onclick();
  r.visibility(true);
  r.visibility(false);
  await flush();
  assert.equal(r.timers.size, 0);
  assert.equal(r.calls.at(-1).kind, "leave");
});

test("a press replaces an outstanding idle ping without losing its keepalive", async () => {
  const r = await remote();
  let finish;
  r.next.ping = new Promise(resolve => { finish = resolve; });
  const pending = r.ping(1000);
  r.next.ping = {};
  r.point("left", "down", 1);
  await flush();
  for (let i = 0; i < 6; i++) await r.ping(120);
  finish(410);
  await pending;
  await r.ping(120);
  assert.equal(r.calls.filter(c => c.kind === "leave").length, 0);
  r.point("left", "up", 1);
  await flush();
  assert.deepEqual(r.actions().map(a => a.down), [true, false]);
});

test("a lost controller never suggests resending unconfirmed text", async () => {
  const r = await remote();
  r.type("test");
  r.next.input = 410;
  r.send();
  await flush();
  assert.match(r.el("reason").textContent, /核对/);
  assert.equal(r.el("join").hidden, true);
  assert.equal(r.draft.value, "");
});

test("a ping that predates a click cannot restore the old editor or send to it", async () => {
  const r = await remote();
  r.type("draft");
  let finish;
  r.next.ping = new Promise(resolve => { finish = resolve; });
  const pending = r.ping(1000);
  r.next.input = {text: false};
  r.point("move", "down", 1);
  r.point("move", "up", 1);
  await flush();
  finish({text: true});
  await pending;
  r.send();
  assert.equal(r.input().length, 1);
  assert.equal(r.draft.value, "draft");
});

test("bounded batches, alternate wheel directions and wrong receipt sequences", async () => {
  const r = await remote();
  r.point("vertical", "down", 1);
  for (let i = 0; i < 12; i++) r.point("vertical", "move", 1, 0, i % 2 ? 0 : 130);
  r.point("vertical", "up", 1);
  for (let i = 0; i < 4; i++) await r.frame();
  assert.equal(r.input().length, 4);
  assert.equal(r.actions().length, 12);
  for (const batch of r.input()) {
    assert.ok(batch.actions.length <= 8);
    assert.ok(batch.actions.reduce((n, a) => n + Math.abs(a.y), 0) <= 32);
  }
  r.next.input = {seq: 0};
  r.type("test");
  r.send();
  await flush();
  assert.equal(r.calls.at(-1).kind, "leave");
  assert.equal(r.draft.value, "");
  assert.match(r.el("reason").textContent, /核对/);
});
